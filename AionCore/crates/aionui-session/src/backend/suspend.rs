//! Self-suspending process controller (007 §F-4 / P0c F-4).
//!
//! A backend that owns a spawned process can let it go idle: after `idle_ttl`
//! with no dispatch, the process is closed (→ Dormant); the next dispatch
//! re-spawns it (with the backend's own `--resume`/`session/load`/`thread/resume`
//! handshake, so the session is logically continuous). The whole suspend/wake
//! dance happens behind ONE lock (`slot`), so there is a single actor and no
//! TOCTOU between "the idle timer closes it" and "a dispatch wakes it" — the
//! design's load-bearing invariant.
//!
//! This controller holds ONLY the process-bound pair `{reader, io}` (a suspend
//! drops them; a wake recreates them). Everything that must survive a suspend —
//! the shared `stdin`, the `event_tx` broadcast, `turn_gen`, and the backend
//! session-id binding (the resume anchor) — stays on the backend itself; the
//! backend's `wake` closure repopulates the shared `stdin` and spawns a fresh
//! reader on the SAME `event_tx`, so subscribers and the FSM never notice.
//!
//! ## OFF by default (production parity)
//! `idle_ttl_ms = None` means "never suspend": the idle timer is not spawned and
//! the slot stays Active for the backend's whole lifetime. In that mode the only
//! added cost per dispatch is one uncontended async-mutex lock + one atomic store
//! — the wire/parse output is byte-identical to the pre-F-4 backend. Suspension
//! is opt-in (a configured ttl), so the hard "claude parse zero-diff" acceptance
//! is unaffected unless a ttl is explicitly set.
//!
//! 007 impact: zero. This lives entirely inside the backend impls (adapter-private
//! interior mutability); it does not touch the reducer, SessionEvent, or the
//! `SessionBackend` trait. The FSM never sees suspend/wake — `Idle` already
//! absorbs everything, and whether the process sleeps underneath is a
//! resource-layer concern.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use tokio::sync::{Mutex, watch};
use tokio::task::{AbortHandle, JoinHandle};

use super::types::BackendError;
use crate::adapter::AgentIo;

/// The process-bound pair a suspend drops and a wake recreates: the reader task
/// draining stdout, and the `AgentIo` whose last clone-drop reaps the child
/// (`kill_on_drop`). Aborting the reader releases its `io` clone; dropping the
/// slot's `io` then reaps the process.
pub struct ProcHandle {
    pub reader: JoinHandle<()>,
    /// Held only as a drop-guard: this is the slot's strong `AgentIo` clone. It is
    /// never read directly — its job is to keep (and, when the slot drops/suspends,
    /// release) the last reference so the `ManagedProcess` is reaped (`kill_on_drop`).
    #[allow(dead_code)]
    pub io: Arc<dyn AgentIo>,
    private_config: Option<super::private_mcp_config::PrivateMcpConfig>,
}

impl ProcHandle {
    pub fn new(reader: JoinHandle<()>, io: Arc<dyn AgentIo>) -> Self {
        Self {
            reader,
            io,
            private_config: None,
        }
    }

    pub(super) fn with_private_config(mut self, config: Option<super::private_mcp_config::PrivateMcpConfig>) -> Self {
        self.private_config = config;
        self
    }
}

/// Active (process live) ⇄ Dormant (idle-suspended; respawns on next dispatch)
/// → TeardownInFlight (uncancellable background teardown actively reaping previous process)
/// → TeardownFailed (previous process kill unconfirmed; blocks respawn until reaped)
/// → Terminated (irreversibly revoked; late background tasks MUST NOT respawn).
enum Slot {
    Active(ProcHandle),
    TeardownInFlight { process: ProcessTeardown, terminal: bool },
    TeardownFailed { io: Arc<dyn AgentIo>, terminal: bool },
    Dormant,
    Terminated,
}

impl Slot {
    fn is_active(&self) -> bool {
        matches!(self, Slot::Active(_))
    }

    fn recover_interrupted_teardown(&mut self) {
        if let Self::TeardownInFlight { process, terminal } = self
            && process.done_rx.has_changed().is_err()
        {
            *self = Self::TeardownFailed {
                io: Arc::clone(&process.io),
                terminal: *terminal,
            };
        }
    }
}

type TeardownResult = watch::Receiver<Option<Result<(), String>>>;

// Keep the process in its slot even if the driver drops before its first poll.
// A closed channel then makes that retained process eligible for retry.
struct ProcessTeardown {
    io: Arc<dyn AgentIo>,
    done_rx: TeardownResult,
}

#[derive(Default)]
struct WakingState {
    terminated: bool,
    taken_by_terminator: bool,
    in_flight: Option<(Option<AbortHandle>, Arc<dyn AgentIo>)>,
    active_early_teardown: Option<ProcessTeardown>,
    failed_early_io: Option<Arc<dyn AgentIo>>,
}

impl WakingState {
    fn recover_interrupted_teardown(&mut self) {
        if self
            .active_early_teardown
            .as_ref()
            .is_some_and(|process| process.done_rx.has_changed().is_err())
        {
            self.failed_early_io = self.active_early_teardown.take().map(|process| process.io);
        }
    }
}

struct SuspendInner {
    slot: Mutex<Slot>,
    terminated: AtomicBool,
    term_tx: watch::Sender<bool>,
    waking: std::sync::Mutex<WakingState>,
    current_abort: std::sync::Mutex<Option<AbortHandle>>,
}

async fn await_teardown_rx(mut rx: watch::Receiver<Option<Result<(), String>>>) -> Result<(), BackendError> {
    loop {
        if let Some(res) = rx.borrow().clone() {
            return res.map_err(BackendError::Transport);
        }
        if rx.changed().await.is_err() {
            return Err(BackendError::Transport(
                "process teardown task aborted unexpectedly".into(),
            ));
        }
    }
}

fn spawn_slot_teardown(
    inner: Arc<SuspendInner>,
    slot: &mut Slot,
    io: Arc<dyn AgentIo>,
    terminal: bool,
) -> TeardownResult {
    let (done_tx, done_rx) = watch::channel(None);
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        *slot = Slot::TeardownFailed { io, terminal };
        let _ = done_tx.send(Some(
            Err("tokio runtime unavailable to confirm process teardown".into()),
        ));
        return done_rx;
    };
    *slot = Slot::TeardownInFlight {
        process: ProcessTeardown {
            io: Arc::clone(&io),
            done_rx: done_rx.clone(),
        },
        terminal,
    };
    rt.spawn(async move {
        let result = io.terminate_checked().await;
        let mut slot = inner.slot.lock().await;
        let terminal = terminal || inner.terminated.load(Ordering::SeqCst);
        *slot = match &result {
            Ok(()) if terminal => Slot::Terminated,
            Ok(()) => Slot::Dormant,
            Err(_) => Slot::TeardownFailed { io, terminal },
        };
        let _ = done_tx.send(Some(result));
    });
    done_rx
}

fn spawn_early_waking_teardown(
    inner: Arc<SuspendInner>,
    waking: &mut WakingState,
    io: Arc<dyn AgentIo>,
) -> TeardownResult {
    let (done_tx, done_rx) = watch::channel(None);
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        waking.failed_early_io = Some(io);
        let _ = done_tx.send(Some(Err(
            "tokio runtime unavailable to confirm waking process teardown".into(),
        )));
        return done_rx;
    };
    waking.active_early_teardown = Some(ProcessTeardown {
        io: Arc::clone(&io),
        done_rx: done_rx.clone(),
    });
    rt.spawn(async move {
        let result = io.terminate_checked().await;
        let mut waking = inner.waking.lock().unwrap_or_else(|e| e.into_inner());
        if result.is_err() {
            waking.failed_early_io = Some(io);
        }
        waking.active_early_teardown = None;
        let _ = done_tx.send(Some(result));
    });
    done_rx
}

/// Self-suspending process lifecycle, shared (`Arc`) between the backend and its
/// idle-timer task. Single-actor: suspend and wake both take `slot`'s lock, so a
/// timer-driven close can never race a dispatch-driven wake (no TOCTOU).
pub struct SuspendController {
    inner: Arc<SuspendInner>,
    /// Last dispatch time (ms). Read by the idle check, written on every wake/note.
    last_activity: AtomicI64,
    /// None = never suspend (production default). Some(ttl) = close after `ttl` ms idle.
    idle_ttl_ms: Option<i64>,
}

impl SuspendController {
    /// Register a child created during wake even if the spawn that owns it is
    /// cancelled or process registry persistence fails before returning.
    pub(super) async fn spawn_waking<T>(
        &self,
        spawn: impl Future<Output = Result<T, aionui_process::ProcessError>>,
    ) -> Result<T, aionui_process::ProcessError> {
        struct WakeSpawnGuard<'a> {
            cleanup: Arc<crate::StartupCleanup>,
            suspend: &'a SuspendController,
        }
        impl Drop for WakeSpawnGuard<'_> {
            fn drop(&mut self) {
                if let Some(io) = self.cleanup.take_spawned_io() {
                    let _ = self.suspend.register_waking_process(None, io);
                }
            }
        }
        let guard = WakeSpawnGuard {
            cleanup: Arc::default(),
            suspend: self,
        };
        let result = guard.cleanup.scope(spawn).await;
        if result.is_ok() {
            guard.cleanup.release();
        } else if let Some(io) = guard.cleanup.take_spawned_io() {
            self.retain_failed_waking_process(io);
        }
        result
    }

    pub(crate) fn register_startup(self: &Arc<Self>) {
        let controller = Arc::clone(self);
        crate::StartupCleanup::register(move || {
            let controller = Arc::clone(&controller);
            async move { controller.terminate_checked().await.map_err(|error| error.to_string()) }
        });
    }

    /// Start Active with an already-spawned process pair.
    pub fn active(handle: ProcHandle, idle_ttl_ms: Option<i64>, now_ms: i64) -> Self {
        let abort = handle.reader.abort_handle();
        let (term_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(SuspendInner {
                slot: Mutex::new(Slot::Active(handle)),
                terminated: AtomicBool::new(false),
                term_tx,
                waking: std::sync::Mutex::new(WakingState::default()),
                current_abort: std::sync::Mutex::new(Some(abort)),
            }),
            last_activity: AtomicI64::new(now_ms),
            idle_ttl_ms,
        }
    }

    /// Whether this controller has been irreversibly terminated.
    pub fn is_terminated(&self) -> bool {
        self.inner.terminated.load(Ordering::SeqCst)
    }

    /// Whether this controller currently holds a live `Slot::Active` process.
    pub fn is_awake(&self) -> bool {
        !self.inner.terminated.load(Ordering::SeqCst) && self.inner.slot.try_lock().is_ok_and(|slot| slot.is_active())
    }

    /// Register a newly spawned child process inside a `wake` closure BEFORE running
    /// its wire handshake (`B08` + `R06`). If `terminate` already fired, aborts
    /// `reader_abort`, hands `io` to the termination path, and fails closed immediately.
    pub fn register_waking_process(
        &self,
        reader_abort: Option<AbortHandle>,
        io: Arc<dyn AgentIo>,
    ) -> Result<(), BackendError> {
        let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminated || self.inner.terminated.load(Ordering::SeqCst) {
            if let Some(abort) = reader_abort {
                abort.abort();
            }
            guard.in_flight = Some((None, io));
            return Err(BackendError::Transport("session backend has been terminated".into()));
        }
        guard.in_flight = Some((reader_abort, io));
        Ok(())
    }

    /// Retain a failed spawn for the next checked teardown or wake attempt.
    pub(crate) fn retain_failed_waking_process(&self, io: Arc<dyn AgentIo>) {
        let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(guard.failed_early_io.is_none(), "wake already owns a failed process");
        guard.failed_early_io = Some(io);
    }

    /// Attach the stdout reader's `AbortHandle` to an already-registered waking
    /// process (`B08` + `R06`). If termination already fired, aborts the reader immediately.
    pub fn attach_waking_reader(&self, reader_abort: AbortHandle) -> Result<(), BackendError> {
        let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
        if guard.terminated || self.inner.terminated.load(Ordering::SeqCst) {
            reader_abort.abort();
            return Err(BackendError::Transport("session backend has been terminated".into()));
        }
        if let Some((slot_abort, _)) = guard.in_flight.as_mut() {
            *slot_abort = Some(reader_abort);
        }
        Ok(())
    }

    /// The configured idle TTL (None = never suspend). Test/diagnostic.
    #[cfg(test)]
    pub fn idle_ttl_ms(&self) -> Option<i64> {
        self.idle_ttl_ms
    }

    /// Last dispatch time (ms). Test/diagnostic.
    #[cfg(test)]
    pub fn last_activity(&self) -> i64 {
        self.last_activity.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) async fn lock_slot_for_test(&self) -> impl Drop + '_ {
        self.inner.slot.lock().await
    }

    /// Ensure the process is live, spawning (resuming) it under the slot lock if
    /// Dormant, then refresh `last_activity`.
    ///
    /// `R06`: Both external future cancellation during `wake()` and failed wakes
    /// hand any registered waking process to an uncancellable slot-hosted
    /// `Slot::TeardownInFlight` task so ownership is NEVER dropped and subsequent
    /// wakes/terminations always wait for the previous process tree to drain.
    pub async fn ensure_awake<F, Fut>(&self, now_ms: i64, wake: F) -> Result<(), BackendError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<ProcHandle, BackendError>>,
    {
        // Drain any in-flight teardown or retry a prior unconfirmed teardown before waking.
        let slot_guard = loop {
            if self.inner.terminated.load(Ordering::SeqCst) {
                return Err(BackendError::Transport("session backend has been terminated".into()));
            }
            let mut slot = self.inner.slot.lock().await;
            if self.inner.terminated.load(Ordering::SeqCst) || matches!(*slot, Slot::Terminated) {
                return Err(BackendError::Transport("session backend has been terminated".into()));
            }
            slot.recover_interrupted_teardown();
            match &*slot {
                Slot::Active(_) => {
                    self.last_activity.store(now_ms, Ordering::SeqCst);
                    return Ok(());
                }
                Slot::TeardownInFlight { process, .. } => {
                    let rx = process.done_rx.clone();
                    drop(slot);
                    await_teardown_rx(rx).await?;
                    continue;
                }
                Slot::TeardownFailed { .. } => {
                    let Slot::TeardownFailed { io, terminal } = std::mem::replace(&mut *slot, Slot::Dormant) else {
                        unreachable!();
                    };
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, terminal);
                    drop(slot);
                    if let Err(err) = await_teardown_rx(rx).await {
                        return Err(BackendError::Transport(format!(
                            "cannot spawn replacement process while previous process teardown is unconfirmed: {err}"
                        )));
                    }
                    continue;
                }
                Slot::Dormant => {
                    // Safety net (`R06`): drain any in-flight or failed early waking teardown
                    // and reap any stray orphan in `waking` before spawning a replacement.
                    let early_rx = {
                        let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recover_interrupted_teardown();
                        if let Some(process) = guard.active_early_teardown.as_ref() {
                            Some(process.done_rx.clone())
                        } else {
                            guard
                                .failed_early_io
                                .take()
                                .map(|io| spawn_early_waking_teardown(Arc::clone(&self.inner), &mut guard, io))
                        }
                    };
                    if let Some(rx) = early_rx {
                        drop(slot);
                        await_teardown_rx(rx).await?;
                        continue;
                    }
                    let stray = {
                        let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                        if !guard.taken_by_terminator {
                            guard.in_flight.take()
                        } else {
                            None
                        }
                    };
                    if let Some((abort, io)) = stray {
                        if let Some(a) = abort {
                            a.abort();
                        }
                        let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, false);
                        drop(slot);
                        await_teardown_rx(rx).await?;
                        continue;
                    }
                    break slot;
                }
                Slot::Terminated => {
                    return Err(BackendError::Transport("session backend has been terminated".into()));
                }
            }
        };

        struct WakeCancelGuard<'a> {
            inner: Arc<SuspendInner>,
            slot: Option<tokio::sync::MutexGuard<'a, Slot>>,
            armed: bool,
        }
        impl Drop for WakeCancelGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let Some(mut slot) = self.slot.take() else {
                    return;
                };
                // Caller future was cancelled mid-`wake()` (`R06`): synchronously transition
                // the slot we already hold to `Slot::TeardownInFlight` and spawn an
                // uncancellable teardown task so the half-woken process is NEVER leaked!
                let orphan = {
                    let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.taken_by_terminator {
                        None
                    } else {
                        guard.in_flight.take()
                    }
                };
                if let Some((abort, io)) = orphan {
                    if let Some(a) = abort {
                        a.abort();
                    }
                    let is_term = self.inner.terminated.load(Ordering::SeqCst);
                    let _ = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, is_term);
                }
            }
        }

        {
            let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
            guard.taken_by_terminator = false;
        }
        let mut cancel_guard = WakeCancelGuard {
            inner: Arc::clone(&self.inner),
            slot: Some(slot_guard),
            armed: true,
        };
        let mut term_rx = self.inner.term_tx.subscribe();
        let wake_res = tokio::select! {
            biased;
            _ = term_rx.wait_for(|&t| t) => {
                Err(BackendError::Transport("session backend has been terminated".into()))
            }
            res = wake() => res,
        };
        cancel_guard.armed = false;
        let mut slot = cancel_guard.slot.take().expect("wake slot guard must still hold slot");
        match wake_res {
            Ok(handle) => {
                let (was_terminated, taken_by_terminator) = {
                    let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = guard.in_flight.take();
                    (
                        guard.terminated || self.inner.terminated.load(Ordering::SeqCst),
                        guard.taken_by_terminator,
                    )
                };
                if was_terminated {
                    if !taken_by_terminator {
                        *slot = Slot::Active(handle);
                    } else {
                        handle.reader.abort();
                    }
                    return Err(BackendError::Transport("session backend has been terminated".into()));
                }
                *self.inner.current_abort.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(handle.reader.abort_handle());
                *slot = Slot::Active(handle);
                self.last_activity.store(now_ms, Ordering::SeqCst);
                Ok(())
            }
            Err(err) => {
                let orphan = {
                    let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.terminated || self.inner.terminated.load(Ordering::SeqCst) || guard.taken_by_terminator {
                        None
                    } else {
                        guard.in_flight.take()
                    }
                };
                if let Some((abort, io)) = orphan {
                    if let Some(a) = abort {
                        a.abort();
                    }
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, false);
                    drop(slot);
                    if let Err(kill_err) = await_teardown_rx(rx).await {
                        return Err(BackendError::Transport(format!(
                            "{err}; failed to reap aborted wake process: {kill_err}"
                        )));
                    }
                }
                Err(err)
            }
        }
    }

    /// Force-close the current active process into `Slot::Dormant` via an
    /// uncancellable `Slot::TeardownInFlight` task (`🔴 #4` / `B07` / `R06`).
    /// Even if the caller future is cancelled mid-kill, the spawned teardown task
    /// keeps ownership in `Slot::TeardownInFlight` until the old process tree is
    /// confirmed dead, preventing any subsequent wake from racing a live process.
    pub async fn force_dormant_for_respawn(&self) -> Result<(), BackendError> {
        loop {
            if self.inner.terminated.load(Ordering::SeqCst) {
                return Err(BackendError::Transport("session backend has been terminated".into()));
            }
            let mut slot = self.inner.slot.lock().await;
            if self.inner.terminated.load(Ordering::SeqCst) || matches!(*slot, Slot::Terminated) {
                return Err(BackendError::Transport("session backend has been terminated".into()));
            }
            slot.recover_interrupted_teardown();
            match &*slot {
                Slot::Active(_) => {
                    *self.inner.current_abort.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let Slot::Active(handle) = std::mem::replace(&mut *slot, Slot::Dormant) else {
                        unreachable!();
                    };
                    handle.reader.abort();
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, handle.io, false);
                    drop(slot);
                    await_teardown_rx(rx).await.map_err(|err| {
                        BackendError::Transport(format!("failed to terminate previous process before respawn: {err}"))
                    })?;
                    return Ok(());
                }
                Slot::TeardownInFlight { process, .. } => {
                    let rx = process.done_rx.clone();
                    drop(slot);
                    await_teardown_rx(rx).await.map_err(|err| {
                        BackendError::Transport(format!("failed to terminate previous process before respawn: {err}"))
                    })?;
                    continue;
                }
                Slot::TeardownFailed { .. } => {
                    let Slot::TeardownFailed { io, terminal } = std::mem::replace(&mut *slot, Slot::Dormant) else {
                        unreachable!();
                    };
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, terminal);
                    drop(slot);
                    await_teardown_rx(rx).await.map_err(|err| {
                        BackendError::Transport(format!("failed to terminate previous process before respawn: {err}"))
                    })?;
                    return Ok(());
                }
                Slot::Dormant => return Ok(()),
                Slot::Terminated => {
                    return Err(BackendError::Transport("session backend has been terminated".into()));
                }
            }
        }
    }

    /// If Active, NOT in a live turn, AND idle past `idle_ttl_ms`, close the
    /// process (abort reader → drop io → `kill_on_drop`) and go Dormant. Returns
    /// whether it suspended. No-op when `idle_ttl_ms` is None.
    pub async fn suspend_if_idle(&self, now_ms: i64, turn_active: bool) -> bool {
        let Some(ttl) = self.idle_ttl_ms else {
            return false;
        };
        if turn_active || self.inner.terminated.load(Ordering::SeqCst) {
            return false;
        }
        let mut slot = self.inner.slot.lock().await;
        if self.inner.terminated.load(Ordering::SeqCst) || matches!(*slot, Slot::Terminated) {
            return false;
        }
        if slot.is_active() && now_ms - self.last_activity.load(Ordering::SeqCst) >= ttl {
            *self.inner.current_abort.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let Slot::Active(handle) = std::mem::replace(&mut *slot, Slot::Dormant) else {
                unreachable!();
            };
            handle.reader.abort(); // release the io clone the reader holds
            let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, handle.io, false);
            drop(slot);
            return await_teardown_rx(rx).await.is_ok();
        }
        false
    }

    /// UNCONDITIONAL irreversible force-terminate with verified subtree teardown
    /// (`B07` + `B08` + `R06`):
    /// - Interrupts any in-flight `Dormant -> wake` handshake BEFORE locking `slot`;
    /// - Hosts every teardown inside an uncancellable task (`active_early_teardown` /
    ///   `Slot::TeardownInFlight`) so concurrent `terminate_checked()` callers ALL wait
    ///   for the same process tree confirmation and external cancellation NEVER drops
    ///   ownership;
    /// - Retains `Slot::TeardownFailed` / `failed_early_io` on failure for retry.
    pub async fn terminate_checked(&self) -> Result<(), BackendError> {
        self.terminate_checked_inner(true).await
    }

    pub(crate) fn terminate_in_background(
        self: &Arc<Self>,
        abort_reader: bool,
    ) -> Result<JoinHandle<Result<(), BackendError>>, BackendError> {
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| BackendError::Transport("tokio runtime unavailable to confirm process teardown".into()))?;
        self.inner.terminated.store(true, Ordering::SeqCst);
        self.inner.term_tx.send_replace(true);
        let controller = Arc::clone(self);
        Ok(rt.spawn(async move { controller.terminate_checked_inner(abort_reader).await }))
    }

    async fn terminate_checked_inner(&self, abort_reader: bool) -> Result<(), BackendError> {
        let mut early_err: Option<BackendError> = None;
        loop {
            let early_rx = {
                let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                guard.terminated = true;
                self.inner.terminated.store(true, Ordering::SeqCst);
                self.inner.term_tx.send_replace(true);
                guard.recover_interrupted_teardown();
                if let Some(process) = guard.active_early_teardown.as_ref() {
                    Some(process.done_rx.clone())
                } else if let Some((abort, io)) = guard.in_flight.take() {
                    guard.taken_by_terminator = true;
                    if abort_reader && let Some(a) = abort {
                        a.abort();
                    }
                    Some(spawn_early_waking_teardown(Arc::clone(&self.inner), &mut guard, io))
                } else {
                    guard
                        .failed_early_io
                        .take()
                        .map(|io| spawn_early_waking_teardown(Arc::clone(&self.inner), &mut guard, io))
                }
            };
            if let Some(rx) = early_rx
                && let Err(e) = await_teardown_rx(rx).await
            {
                early_err = Some(e);
            }

            let mut slot = self.inner.slot.lock().await;
            // A wake may publish its process or a failed spawn while the terminator waits for the slot.
            let needs_early_retry = {
                let guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_early_teardown.is_some()
                    || guard.in_flight.is_some()
                    || (early_err.is_none() && guard.failed_early_io.is_some())
            };
            if needs_early_retry {
                drop(slot);
                continue;
            }

            *self.inner.current_abort.lock().unwrap_or_else(|e| e.into_inner()) = None;
            slot.recover_interrupted_teardown();
            match &*slot {
                Slot::TeardownInFlight { process, .. } => {
                    let rx = process.done_rx.clone();
                    drop(slot);
                    await_teardown_rx(rx).await?;
                    continue;
                }
                Slot::Active(_) => {
                    let Slot::Active(handle) = std::mem::replace(&mut *slot, Slot::Terminated) else {
                        unreachable!();
                    };
                    if abort_reader {
                        handle.reader.abort();
                    }
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, handle.io, true);
                    drop(slot);
                    await_teardown_rx(rx).await?;
                    return match early_err {
                        Some(err) => Err(err),
                        None => Ok(()),
                    };
                }
                Slot::TeardownFailed { .. } => {
                    let Slot::TeardownFailed { io, .. } = std::mem::replace(&mut *slot, Slot::Terminated) else {
                        unreachable!();
                    };
                    let rx = spawn_slot_teardown(Arc::clone(&self.inner), &mut slot, io, true);
                    drop(slot);
                    await_teardown_rx(rx).await?;
                    return match early_err {
                        Some(err) => Err(err),
                        None => Ok(()),
                    };
                }
                Slot::Dormant | Slot::Terminated => {
                    *slot = Slot::Terminated;
                    return match early_err {
                        Some(err) => Err(err),
                        None => Ok(()),
                    };
                }
            }
        }
    }

    /// UNCONDITIONAL irreversible force-terminate: transition `Active | Dormant →
    /// Terminated` so no subsequent `ensure_awake` from a late background task can
    /// respawn an orphan process. Ordering is load-bearing: abort the reader FIRST,
    /// THEN group-kill the process so the kill does not surface a spurious
    /// `SessionEvent::Detached`.
    pub async fn terminate(&self) {
        if let Err(err) = self.terminate_checked().await {
            tracing::warn!(error = %err, "SuspendController::terminate: process teardown unconfirmed");
        }
    }

    /// Sync teardown for the backend's `Drop`: mark terminated and abort the live
    /// reader (if any) so its `AgentIo` clone releases and the child is reaped.
    pub fn abort_on_drop(&self) {
        self.inner.terminated.store(true, Ordering::SeqCst);
        self.inner.term_tx.send_replace(true);
        {
            let mut guard = self.inner.waking.lock().unwrap_or_else(|e| e.into_inner());
            guard.terminated = true;
            if let Some((Some(abort), _)) = guard.in_flight.take() {
                abort.abort();
            }
        }
        if let Some(h) = self
            .inner
            .current_abort
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
    }

    /// Test/diagnostic: is the process currently live?
    #[cfg(test)]
    pub async fn is_active(&self) -> bool {
        self.inner.slot.lock().await.is_active()
    }

    /// Test-only: the live reader's abort handle (mirrors the slot's reader), so a
    /// backend test can assert drop/suspend actually aborted it.
    #[cfg(test)]
    pub fn current_abort_handle(&self) -> Option<AbortHandle> {
        self.inner
            .current_abort
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Spawn the per-backend idle timer: every `check_interval_ms`, ask the
/// controller to suspend if idle AND no turn is in flight. Returns None when
/// `idle_ttl_ms` is None (the production default — no timer, no suspension). The
/// task holds a `Weak` so it exits once the backend (and its controller) drops;
/// the backend also aborts the returned handle in its `Drop` (belt-and-suspenders).
/// `now` is injected for determinism in tests; `turn_active` reports whether a
/// turn is currently in flight (the backend's live turn flag) so a streaming turn
/// is never suspended mid-flight.
pub fn spawn_idle_timer<N, T, S>(
    controller: &Arc<SuspendController>,
    check_interval_ms: u64,
    now: N,
    turn_active: T,
    on_suspend: S,
) -> Option<JoinHandle<()>>
where
    N: Fn() -> i64 + Send + 'static,
    T: Fn() -> bool + Send + 'static,
    // 009 R6: fired ONCE each time an idle-reap actually suspends. The backend
    // passes a closure that emits `SessionEvent::BackendSuspended` on its event_tx
    // so the orchestrator can clear the workflow_roster (cleanup path 3). Kept as a
    // callback so suspend.rs stays decoupled from SessionEvent (FSM-invisible).
    S: Fn() + Send + 'static,
{
    controller.idle_ttl_ms?;
    let weak = Arc::downgrade(controller);
    Some(tokio::spawn(async move {
        let interval = std::time::Duration::from_millis(check_interval_ms.max(1));
        loop {
            tokio::time::sleep(interval).await;
            let Some(ctrl) = weak.upgrade() else {
                break; // backend dropped → stop the timer
            };
            if ctrl.suspend_if_idle(now(), turn_active()).await {
                on_suspend();
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CountingTerminateIo, FakeAgentIo};
    use std::sync::atomic::AtomicUsize;

    /// Build a `ProcHandle` over a never-exiting fake process + a reader task that
    /// just parks (so abort is observable). Returns the handle + an abort handle to
    /// assert the reader's liveness.
    fn fake_handle() -> (ProcHandle, AbortHandle) {
        let io: Arc<dyn AgentIo> = Arc::from(Box::new(FakeAgentIo::never_exits(Vec::new())) as Box<dyn AgentIo>);
        let reader = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let abort = reader.abort_handle();
        (ProcHandle::new(reader, io), abort)
    }

    #[tokio::test]
    async fn panicking_teardown_under_slot_contention_retains_process_for_retry() {
        struct PanicOnce {
            calls: AtomicUsize,
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait::async_trait]
        impl AgentIo for PanicOnce {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                None
            }
            async fn wait_for_exit(&self) -> Option<crate::ExitStatusLite> {
                None
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.started.notify_one();
                    self.release.notified().await;
                    panic!("simulated teardown panic");
                }
                Ok(())
            }
        }

        let io = Arc::new(PanicOnce {
            calls: AtomicUsize::new(0),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let handle = ProcHandle::new(tokio::spawn(std::future::pending()), io.clone());
        let controller = SuspendController::active(handle, None, 0);
        let mut first = Box::pin(controller.terminate_checked());
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        io.started.notified().await;
        let slot = controller.inner.slot.lock().await;
        io.release.notify_one();
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("aborted unexpectedly"));
        assert!(matches!(&*slot, Slot::TeardownInFlight { .. }));
        drop(slot);
        controller.terminate_checked().await.unwrap();
        assert!(matches!(*controller.inner.slot.lock().await, Slot::Terminated));
        assert_eq!(io.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn early_waking_teardown_without_runtime_returns_error_without_relocking() {
        use futures_util::FutureExt as _;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let controller = runtime.block_on(async {
            let (handle, _) = fake_handle();
            let controller = SuspendController::active(handle, None, 0);
            controller.force_dormant_for_respawn().await.unwrap();
            controller
                .register_waking_process(None, Arc::new(FakeAgentIo::never_exits(Vec::new())))
                .unwrap();
            controller
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = controller.terminate_checked().now_or_never();
            tx.send(result).unwrap();
            controller
        });
        let error = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .expect("no-runtime teardown must return synchronously")
            .unwrap_err();
        assert!(error.to_string().contains("tokio runtime unavailable"));
        let controller = thread.join().unwrap();
        runtime.block_on(controller.terminate_checked()).unwrap();
    }

    #[tokio::test]
    async fn off_by_default_never_suspends() {
        let (h, _a) = fake_handle();
        let ctrl = SuspendController::active(h, None, 0);
        assert!(ctrl.is_active().await);
        // Even long past any ttl, suspend is a no-op when idle_ttl is None.
        assert!(!ctrl.suspend_if_idle(1_000_000, false).await);
        assert!(
            ctrl.is_active().await,
            "None ttl → stays Active forever (production parity)"
        );
    }

    #[tokio::test]
    async fn suspends_after_ttl_then_wakes() {
        let (h, abort0) = fake_handle();
        let ctrl = SuspendController::active(h, Some(100), 0);

        // Not idle yet (50 < 100) → no suspend.
        assert!(!ctrl.suspend_if_idle(50, false).await);
        assert!(ctrl.is_active().await);

        // Idle past ttl → suspends + aborts the reader.
        assert!(ctrl.suspend_if_idle(150, false).await);
        assert!(!ctrl.is_active().await);
        for _ in 0..40 {
            if abort0.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            abort0.is_finished(),
            "suspend aborts the old reader (releases its io clone)"
        );

        // Next dispatch wakes via the backend's wake closure.
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w = woke.clone();
        ctrl.ensure_awake(200, || async move {
            w.store(true, Ordering::SeqCst);
            let (h2, _) = fake_handle();
            Ok(h2)
        })
        .await
        .unwrap();
        assert!(woke.load(Ordering::SeqCst), "Dormant → wake closure ran");
        assert!(ctrl.is_active().await, "woke back to Active");
        assert_eq!(ctrl.last_activity(), 200);
    }

    #[tokio::test]
    async fn recent_dispatch_blocks_suspend_no_toctou() {
        // The single-actor invariant: a dispatch that just refreshed last_activity
        // (via ensure_awake on an already-Active slot) prevents an idle-close.
        let (h, _a) = fake_handle();
        let ctrl = SuspendController::active(h, Some(100), 0);
        // ensure_awake on an Active slot just refreshes last_activity (no wake).
        ctrl.ensure_awake(100, || async { panic!("must not wake an Active slot") })
            .await
            .unwrap();
        // last_activity=100; idle check at 150 sees only 50ms → must NOT close.
        assert!(!ctrl.suspend_if_idle(150, false).await);
        assert!(ctrl.is_active().await);
    }

    #[tokio::test]
    async fn turn_active_blocks_suspend_even_when_idle() {
        // The #1-critical guard: a long-running turn keeps last_activity pinned at
        // dispatch time (it only moves on Send), so without the turn_active gate the
        // idle timer would abort the reader mid-turn. With the gate, an idle-past-ttl
        // check that reports turn_active=true must NOT close the slot.
        let (h, _a) = fake_handle();
        let ctrl = SuspendController::active(h, Some(100), 0);
        // Way past the ttl, but a turn is in flight → must stay Active.
        assert!(!ctrl.suspend_if_idle(10_000, true).await, "never suspend a live turn");
        assert!(ctrl.is_active().await, "live turn kept the process resident");
        // Once the turn ends (turn_active=false) the same idle check suspends.
        assert!(ctrl.suspend_if_idle(10_000, false).await);
        assert!(!ctrl.is_active().await);
    }

    #[tokio::test]
    async fn wake_failure_leaves_dormant() {
        let (h, _a) = fake_handle();
        let ctrl = SuspendController::active(h, Some(100), 0);
        assert!(ctrl.suspend_if_idle(200, false).await);
        let r = ctrl
            .ensure_awake(300, || async { Err(BackendError::Transport("boom".into())) })
            .await;
        assert!(matches!(r, Err(BackendError::Transport(_))));
        assert!(
            !ctrl.is_active().await,
            "failed wake leaves the slot Dormant, not half-spawned"
        );
    }

    /// Build an Active controller over a terminate-counting io + a parked reader.
    /// Returns (controller, reader abort handle, terminate-call counter).
    fn counting_ctrl() -> (SuspendController, AbortHandle, Arc<AtomicUsize>) {
        let io = CountingTerminateIo::new();
        let counter = io.terminate_counter();
        let io: Arc<dyn AgentIo> = Arc::from(Box::new(io) as Box<dyn AgentIo>);
        let reader = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let abort = reader.abort_handle();
        let ctrl = SuspendController::active(ProcHandle::new(reader, io), None, 0);
        (ctrl, abort, counter)
    }

    /// T1 (spec §10.2): `terminate` aborts the live reader FIRST and group-kills
    /// the io EXACTLY ONCE, then leaves the slot Dormant with `current_abort`
    /// cleared — the unconditional Active→Dormant teardown for the force-kill path.
    #[tokio::test]
    async fn terminate_aborts_reader_and_group_kills_once() {
        let (ctrl, abort, counter) = counting_ctrl();
        assert!(ctrl.is_active().await);

        ctrl.terminate().await;

        for _ in 0..40 {
            if abort.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(abort.is_finished(), "terminate aborts the live reader");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "terminate group-kills the io exactly once"
        );
        assert!(!ctrl.is_active().await, "terminate leaves the slot Dormant");
        assert!(ctrl.current_abort_handle().is_none(), "terminate clears current_abort");
    }

    /// `terminate` on an already-Dormant slot is a no-op: no io.terminate, no panic.
    #[tokio::test]
    async fn terminate_on_dormant_is_noop() {
        let (ctrl, _abort, counter) = counting_ctrl();
        ctrl.terminate().await; // Active → Dormant, counts once
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        ctrl.terminate().await; // already Dormant → no-op
        assert_eq!(counter.load(Ordering::SeqCst), 1, "second terminate is a no-op");
    }

    #[tokio::test]
    async fn abort_on_drop_aborts_live_reader() {
        let (h, abort0) = fake_handle();
        let ctrl = SuspendController::active(h, None, 0);
        assert!(!abort0.is_finished());
        ctrl.abort_on_drop();
        for _ in 0..40 {
            if abort0.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(abort0.is_finished(), "abort_on_drop aborts the live reader");
    }

    #[tokio::test]
    async fn idle_timer_not_spawned_when_off() {
        let (h, _a) = fake_handle();
        let ctrl = Arc::new(SuspendController::active(h, None, 0));
        assert!(
            spawn_idle_timer(&ctrl, 10, || 0, || false, || {}).is_none(),
            "no timer when idle_ttl is None"
        );
    }

    #[tokio::test]
    async fn idle_timer_suspends_when_on() {
        let (h, abort0) = fake_handle();
        let ctrl = Arc::new(SuspendController::active(h, Some(20), 0));
        // A monotonically-advancing clock so the timer eventually crosses the ttl.
        let clock = Arc::new(AtomicI64::new(0));
        let c = clock.clone();
        // 009 R6: the on_suspend callback must fire exactly when an idle-reap happens.
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = fired.clone();
        let timer = spawn_idle_timer(
            &ctrl,
            5,
            move || c.fetch_add(50, Ordering::SeqCst) + 50,
            || false,
            move || f.store(true, Ordering::SeqCst),
        )
        .expect("timer spawned when ttl is Some");
        // Within ~1s the timer must observe idle and suspend.
        let mut suspended = false;
        for _ in 0..100 {
            if !ctrl.is_active().await {
                suspended = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        timer.abort();
        assert!(suspended, "the idle timer suspended the idle process");
        assert!(abort0.is_finished(), "timer-driven suspend aborted the reader");
        assert!(
            fired.load(Ordering::SeqCst),
            "009 R6: on_suspend fired on the idle-reap"
        );
    }

    #[tokio::test]
    async fn terminated_controller_refuses_late_ensure_awake_without_spawning() {
        let (ctrl, _abort, counter) = counting_ctrl();
        ctrl.terminate().await;
        assert!(ctrl.is_terminated());
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        let woke = Arc::new(AtomicBool::new(false));
        let w = woke.clone();
        let err = ctrl
            .ensure_awake(500, || async move {
                w.store(true, Ordering::SeqCst);
                let (h2, _) = fake_handle();
                Ok(h2)
            })
            .await
            .expect_err("terminated controller must reject late ensure_awake");
        assert!(matches!(err, BackendError::Transport(ref m) if m.contains("terminated")));
        assert!(
            !woke.load(Ordering::SeqCst),
            "late background task must NEVER respawn a terminated session"
        );
    }

    #[tokio::test]
    async fn ensure_awake_racing_terminate_still_runs_io_terminate_once() {
        let (ctrl, abort, counter) = counting_ctrl();
        // Simulate `terminate()` setting `self.terminated = true` right before an
        // already-queued `ensure_awake` acquires `self.slot.lock()`.
        ctrl.inner.terminated.store(true, Ordering::SeqCst);
        let err = ctrl
            .ensure_awake(100, || async { unreachable!("must not wake") })
            .await
            .expect_err("ensure_awake must observe terminated latch");
        assert!(matches!(err, BackendError::Transport(_)));
        // `ensure_awake` MUST NOT have overwritten `Slot::Active(handle)` to `Slot::Terminated`:
        // `terminate()` must still run `handle.io.terminate().await` and abort the reader!
        ctrl.terminate().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "terminate() must still invoke io.terminate() even when ensure_awake acquired the lock first"
        );
        for _ in 0..40 {
            if abort.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(abort.is_finished());
    }

    struct FlakyTerminateIo {
        fail_first: AtomicBool,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentIo for FlakyTerminateIo {
        async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
            None
        }
        async fn wait_for_exit(&self) -> Option<crate::event::ExitStatusLite> {
            std::future::pending().await
        }
        async fn terminate_checked(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_first.swap(false, Ordering::SeqCst) {
                Err("simulated Windows JobObject still has 1 active child".into())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn terminate_interrupts_blocked_dormant_wake_handshake_immediately() {
        let (h0, _abort0) = fake_handle();
        let ctrl = Arc::new(SuspendController::active(h0, Some(10), 0));
        assert!(ctrl.suspend_if_idle(100, false).await, "must suspend to Dormant first");

        let waking_io_obj = CountingTerminateIo::new();
        let waking_kills = waking_io_obj.terminate_counter();
        let waking_io: Arc<dyn AgentIo> = Arc::from(Box::new(waking_io_obj) as Box<dyn AgentIo>);

        let (spawned_tx, spawned_rx) = tokio::sync::oneshot::channel();
        let ctrl_wake = Arc::clone(&ctrl);
        let wake_task = tokio::spawn(async move {
            let ctrl_inner = Arc::clone(&ctrl_wake);
            ctrl_wake
                .ensure_awake(200, || async move {
                    let reader = tokio::spawn(async {
                        std::future::pending::<()>().await;
                    });
                    ctrl_inner.register_waking_process(Some(reader.abort_handle()), Arc::clone(&waking_io))?;
                    let _ = spawned_tx.send(());
                    // Simulate child refusing to read stdin so resume handshake blocks indefinitely!
                    std::future::pending::<Result<ProcHandle, BackendError>>().await
                })
                .await
        });

        spawned_rx.await.expect("wake spawned child and blocked in handshake");

        // `terminate_checked` MUST NOT deadlock behind `ensure_awake`'s `slot` lock (`B08`)!
        tokio::time::timeout(std::time::Duration::from_secs(1), ctrl.terminate_checked())
            .await
            .expect("terminate_checked must interrupt blocked Dormant->wake within 1s")
            .expect("terminate_checked must succeed");

        let wake_err = tokio::time::timeout(std::time::Duration::from_secs(1), wake_task)
            .await
            .expect("blocked ensure_awake must exit promptly on terminate")
            .unwrap()
            .expect_err("interrupted ensure_awake must return Err");
        assert!(matches!(wake_err, BackendError::Transport(ref m) if m.contains("terminated")));
        assert_eq!(
            waking_kills.load(Ordering::SeqCst),
            1,
            "terminate_checked must reap the half-woken child process exactly once"
        );
    }

    #[tokio::test]
    async fn terminate_checked_propagates_teardown_failure_and_retains_handle_for_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let io: Arc<dyn AgentIo> = Arc::new(FlakyTerminateIo {
            fail_first: AtomicBool::new(true),
            calls: Arc::clone(&calls),
        });
        let reader = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let ctrl = SuspendController::active(ProcHandle::new(reader, io), None, 0);

        let err = ctrl
            .terminate_checked()
            .await
            .expect_err("first terminate_checked must surface JobObject teardown failure (B07)");
        assert!(matches!(err, BackendError::Transport(ref m) if m.contains("JobObject")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Retrying `terminate_checked` must re-attempt killing the retained `Slot::TeardownFailed` handle!
        ctrl.terminate_checked()
            .await
            .expect("second terminate_checked must succeed once child drains");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancelled_wake_and_respawn_retain_teardown_ownership_and_serialize_concurrent_terminators() {
        struct GatedTerminateIo {
            started: Arc<AtomicBool>,
            started_notify: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            finished: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl AgentIo for GatedTerminateIo {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                None
            }
            async fn wait_for_exit(&self) -> Option<crate::event::ExitStatusLite> {
                std::future::pending().await
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                self.started.store(true, Ordering::SeqCst);
                self.started_notify.notify_waiters();
                self.release.notified().await;
                self.finished.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
        async fn wait_started(flag: &AtomicBool, notify: &tokio::sync::Notify) {
            while !flag.load(Ordering::SeqCst) {
                let notified = notify.notified();
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        }

        // 1) `R06`: External cancellation of `force_dormant_for_respawn` MUST NOT lose
        //    process ownership — subsequent `ensure_awake` MUST wait for the old process
        //    to finish terminating before spawning the replacement!
        let started1 = Arc::new(AtomicBool::new(false));
        let started1_notify = Arc::new(tokio::sync::Notify::new());
        let release1 = Arc::new(tokio::sync::Notify::new());
        let finished1 = Arc::new(AtomicBool::new(false));
        let io1: Arc<dyn AgentIo> = Arc::new(GatedTerminateIo {
            started: Arc::clone(&started1),
            started_notify: Arc::clone(&started1_notify),
            release: Arc::clone(&release1),
            finished: Arc::clone(&finished1),
        });
        let r1 = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let ctrl1 = Arc::new(SuspendController::active(ProcHandle::new(r1, io1), Some(10), 0));
        let respawn_task = {
            let c = Arc::clone(&ctrl1);
            tokio::spawn(async move { c.force_dormant_for_respawn().await })
        };
        wait_started(&started1, &started1_notify).await;
        // Cancel the caller future mid-teardown!
        respawn_task.abort();
        let _ = respawn_task.await;

        let wake_spawned = Arc::new(AtomicBool::new(false));
        let wake_task = {
            let c = Arc::clone(&ctrl1);
            let s = Arc::clone(&wake_spawned);
            tokio::spawn(async move {
                c.ensure_awake(50, || async move {
                    s.store(true, Ordering::SeqCst);
                    let (h, _) = fake_handle();
                    Ok(h)
                })
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !wake_spawned.load(Ordering::SeqCst),
            "ensure_awake must NOT spawn replacement while cancelled respawn teardown is still running (R06)"
        );
        release1.notify_one();
        wake_task.await.unwrap().expect("wake succeeds once teardown completes");
        assert!(finished1.load(Ordering::SeqCst));
        assert!(wake_spawned.load(Ordering::SeqCst));

        // 2) `R06`: External cancellation of `ensure_awake` mid-wake MUST still reap the
        //    half-woken child before a second `ensure_awake` spawns another process!
        assert!(ctrl1.suspend_if_idle(200, false).await);
        let started2 = Arc::new(AtomicBool::new(false));
        let started2_notify = Arc::new(tokio::sync::Notify::new());
        let release2 = Arc::new(tokio::sync::Notify::new());
        let finished2 = Arc::new(AtomicBool::new(false));
        let io2: Arc<dyn AgentIo> = Arc::new(GatedTerminateIo {
            started: Arc::clone(&started2),
            started_notify: Arc::clone(&started2_notify),
            release: Arc::clone(&release2),
            finished: Arc::clone(&finished2),
        });
        let (reg_tx, reg_rx) = tokio::sync::oneshot::channel();
        let cancelled_wake = {
            let c = Arc::clone(&ctrl1);
            tokio::spawn(async move {
                let c_inner = Arc::clone(&c);
                c.ensure_awake(300, || async move {
                    c_inner.register_waking_process(None, Arc::clone(&io2))?;
                    let _ = reg_tx.send(());
                    std::future::pending::<Result<ProcHandle, BackendError>>().await
                })
                .await
            })
        };
        reg_rx.await.unwrap();
        cancelled_wake.abort();
        let _ = cancelled_wake.await;
        wait_started(&started2, &started2_notify).await;

        let second_wake_spawned = Arc::new(AtomicBool::new(false));
        let second_wake = {
            let c = Arc::clone(&ctrl1);
            let s = Arc::clone(&second_wake_spawned);
            tokio::spawn(async move {
                c.ensure_awake(400, || async move {
                    s.store(true, Ordering::SeqCst);
                    let (h, _) = fake_handle();
                    Ok(h)
                })
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !second_wake_spawned.load(Ordering::SeqCst),
            "second ensure_awake must wait for cancelled wake's orphan process to be reaped (R06)"
        );
        release2.notify_one();
        second_wake
            .await
            .unwrap()
            .expect("second wake succeeds after orphan reaped");
        assert!(finished2.load(Ordering::SeqCst));

        // 3) `R06`: Two concurrent `terminate_checked()` callers MUST BOTH wait until
        //    the underlying teardown completes (second caller never returns early).
        let started3 = Arc::new(AtomicBool::new(false));
        let started3_notify = Arc::new(tokio::sync::Notify::new());
        let release3 = Arc::new(tokio::sync::Notify::new());
        let finished3 = Arc::new(AtomicBool::new(false));
        let io3: Arc<dyn AgentIo> = Arc::new(GatedTerminateIo {
            started: Arc::clone(&started3),
            started_notify: Arc::clone(&started3_notify),
            release: Arc::clone(&release3),
            finished: Arc::clone(&finished3),
        });
        let r3 = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let ctrl3 = Arc::new(SuspendController::active(ProcHandle::new(r3, io3), None, 0));
        let t1 = {
            let c = Arc::clone(&ctrl3);
            tokio::spawn(async move { c.terminate_checked().await })
        };
        wait_started(&started3, &started3_notify).await;
        let t2_done = Arc::new(AtomicBool::new(false));
        let t2 = {
            let c = Arc::clone(&ctrl3);
            let d = Arc::clone(&t2_done);
            tokio::spawn(async move {
                let res = c.terminate_checked().await;
                d.store(true, Ordering::SeqCst);
                res
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !t2_done.load(Ordering::SeqCst),
            "concurrent second terminate_checked must wait for first teardown confirmation (R06)"
        );
        release3.notify_one();
        t1.await.unwrap().expect("t1 ok");
        t2.await.unwrap().expect("t2 ok");
        assert!(finished3.load(Ordering::SeqCst));
    }
}
