//! Shared runtime state for all agent managers.
//!
//! Each `*AgentManager` composes a single `AgentRuntime` to hold its
//! identity (`conversation_id`, `workspace`), status, last-activity
//! timestamp, and the event broadcast channel. This collapses five
//! fields that were repeated across every manager into one value
//! object, and makes the invariant `emit_finish` = (status ← Finished
//! AND broadcast Finish) enforceable in a single place.
//!
//! See target.md §6.1 / §6.4 SM1. Stage 7 of the refactor plan.

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::broadcast;

use aionui_api_types::AgentStreamErrorData;
use aionui_common::{ConversationStatus, TimestampMs, now_ms};

use crate::protocol::events::{AgentStreamEvent, ErrorEventData, FinishEventData};

#[derive(Debug, Default)]
struct IdleAdmissionState {
    /// Irreversible permanent revocation set ONLY by explicit `revoke()` or a
    /// committed idle stop (`R09`). NEVER cleared back to `false` once set!
    permanently_revoked: bool,
    /// Temporary, revocable idle-stop claim token (`Some(token)` while claimed, `R09`).
    /// Blocks new `enter_send()` while held, and is automatically invalidated (`None`)
    /// if late background work registers (`count > 0`) before `commit`!
    active_claim_token: Option<u64>,
    next_claim_token: u64,
    in_flight_sends: usize,
    live_background_tasks: usize,
}

/// Shared per-instance admission gate (`B11` + `R09`) serializing `send_message` /
/// `deliver_midturn` and late background-task registrations against single-chat and
/// whole-team atomic idle stop checks.
#[derive(Clone, Debug, Default)]
pub struct IdleAdmissionGate {
    inner: Arc<Mutex<IdleAdmissionState>>,
    // Idle predicates can read the count while already holding the gate.
    live_background_tasks: Arc<AtomicUsize>,
}

pub struct IdleSendGuard {
    inner: Arc<Mutex<IdleAdmissionState>>,
}

impl Drop for IdleSendGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight_sends = guard.in_flight_sends.saturating_sub(1);
    }
}

/// Reversible idle-stop claim (`B11` + `R09`): holds an ephemeral `token` rather
/// than mutating `permanently_revoked`, so dropping an uncommitted guard NEVER
/// clears a permanent revocation that occurred concurrently, and whole-team
/// commit atomically verifies every member's token is still valid (not invalidated
/// by late background work).
pub struct IdleStopClaimGuard {
    inner: Option<Arc<Mutex<IdleAdmissionState>>>,
    token: u64,
    committed: bool,
}

impl IdleStopClaimGuard {
    pub fn noop() -> Self {
        Self {
            inner: None,
            token: 0,
            committed: false,
        }
    }

    /// Commit a single-member idle-stop claim if its `token` is still active and
    /// no late background work or explicit revocation invalidated it (`R09`).
    pub fn commit(mut self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            self.committed = true;
            return true;
        };
        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.permanently_revoked
            || guard.active_claim_token != Some(self.token)
            || guard.in_flight_sends > 0
            || guard.live_background_tasks > 0
        {
            return false;
        }
        guard.permanently_revoked = true;
        guard.active_claim_token = None;
        self.committed = true;
        true
    }

    /// Atomically verify and commit ALL member claims in fixed pointer-address
    /// order (`R09` — strictly acyclic leaf locking with zero `.await`).
    ///
    /// Returns `true` and marks every member `permanently_revoked = true` iff EVERY
    /// claim's token is still intact (`active_claim_token == Some(token)`),
    /// `in_flight_sends == 0`, `live_background_tasks == 0`, `!permanently_revoked`,
    /// AND `extra_verify(idx)` holds under the combined leaf locks. Otherwise
    /// leaves all claims uncommitted so `Drop` cleanly releases only matching
    /// ephemeral tokens without touching `permanently_revoked`.
    pub fn commit_all_if_valid<F>(claims: &mut [Self], mut extra_verify: F) -> bool
    where
        F: FnMut(usize) -> bool,
    {
        let mut unique_arcs: Vec<(usize, Arc<Mutex<IdleAdmissionState>>)> = Vec::with_capacity(claims.len());
        for claim in claims.iter() {
            if let Some(arc) = claim.inner.as_ref() {
                let addr = Arc::as_ptr(arc) as usize;
                if unique_arcs.iter().all(|(existing, _)| *existing != addr) {
                    unique_arcs.push((addr, Arc::clone(arc)));
                }
            }
        }
        unique_arcs.sort_unstable_by_key(|(addr, _)| *addr);

        let mut locked: Vec<(usize, std::sync::MutexGuard<'_, IdleAdmissionState>)> =
            Vec::with_capacity(unique_arcs.len());
        for (addr, arc) in &unique_arcs {
            locked.push((*addr, arc.lock().unwrap_or_else(|e| e.into_inner())));
        }

        for (idx, claim) in claims.iter().enumerate() {
            if let Some(arc) = claim.inner.as_ref() {
                let addr = Arc::as_ptr(arc) as usize;
                let pos = locked
                    .binary_search_by_key(&addr, |(a, _)| *a)
                    .expect("sorted unique lock address exists");
                let state = &locked[pos].1;
                if state.permanently_revoked
                    || state.active_claim_token != Some(claim.token)
                    || state.in_flight_sends > 0
                    || state.live_background_tasks > 0
                {
                    return false;
                }
            }
            if !extra_verify(idx) {
                return false;
            }
        }

        for claim in claims.iter_mut() {
            if let Some(arc) = claim.inner.as_ref() {
                let addr = Arc::as_ptr(arc) as usize;
                let pos = locked
                    .binary_search_by_key(&addr, |(a, _)| *a)
                    .expect("sorted unique lock address exists");
                let state = &mut locked[pos].1;
                state.permanently_revoked = true;
                state.active_claim_token = None;
            }
            claim.committed = true;
        }
        true
    }
}

impl Drop for IdleStopClaimGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(inner) = self.inner.as_ref() {
            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active_claim_token == Some(self.token) {
                guard.active_claim_token = None;
            }
        }
    }
}

impl IdleAdmissionGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enter_send(&self) -> Option<IdleSendGuard> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.permanently_revoked || guard.active_claim_token.is_some() {
            return None;
        }
        guard.in_flight_sends = guard.in_flight_sends.saturating_add(1);
        Some(IdleSendGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    pub fn set_live_background_tasks(&self, count: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.permanently_revoked && count > 0 {
            return;
        }
        guard.live_background_tasks = count;
        if count > 0 {
            // `R09`: any late background-task registration on a claimed member
            // immediately invalidates its uncommitted `active_claim_token` so
            // `commit()` / `commit_all_if_valid()` rejects the idle stop!
            guard.active_claim_token = None;
        }
        self.live_background_tasks.store(count, Ordering::SeqCst);
    }

    pub fn live_background_tasks(&self) -> usize {
        self.live_background_tasks.load(Ordering::SeqCst)
    }

    pub fn try_claim_idle_stop<F>(&self, predicate: F) -> Option<IdleStopClaimGuard>
    where
        F: FnOnce() -> bool,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.permanently_revoked
            || guard.active_claim_token.is_some()
            || guard.in_flight_sends > 0
            || guard.live_background_tasks > 0
        {
            return None;
        }
        if !predicate() {
            return None;
        }
        guard.next_claim_token = guard.next_claim_token.wrapping_add(1).max(1);
        let token = guard.next_claim_token;
        guard.active_claim_token = Some(token);
        Some(IdleStopClaimGuard {
            inner: Some(Arc::clone(&self.inner)),
            token,
            committed: false,
        })
    }

    pub fn revoke(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.permanently_revoked = true;
        guard.active_claim_token = None;
    }

    pub fn is_revoked(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).permanently_revoked
    }
}

#[cfg(test)]
#[test]
fn team_idle_commit_serializes_published_background_count() {
    let member_a = IdleAdmissionGate::new();
    let member_b = IdleAdmissionGate::new();
    let mut claims = [
        member_a.try_claim_idle_stop(|| true).unwrap(),
        member_b.try_claim_idle_stop(|| true).unwrap(),
    ];
    let intersect = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            intersect.wait();
            member_a.set_live_background_tasks(1);
        });
        assert!(IdleStopClaimGuard::commit_all_if_valid(&mut claims, |index| {
            if index == 1 {
                // A has already been checked. Both gates remain locked
                // while its background-task registration competes with commit.
                intersect.wait();
            }
            assert_eq!(member_a.live_background_tasks(), 0);
            true
        }));
    });
    assert!(member_a.is_revoked());
    assert!(member_b.is_revoked());
    assert_eq!(member_a.live_background_tasks(), 0);
}

#[derive(Clone)]
pub struct AgentRuntime {
    conversation_id: Arc<str>,
    workspace: Arc<str>,
    status: Arc<RwLock<Option<ConversationStatus>>>,
    last_activity: Arc<AtomicI64>,
    event_tx: broadcast::Sender<AgentStreamEvent>,
    idle_gate: IdleAdmissionGate,
}

impl AgentRuntime {
    /// Construct a new runtime.
    ///
    /// `channel_capacity` is the broadcast buffer size for `event_tx`.
    /// Recommended: 256 (see target.md §17 D2). Callers that need a
    /// different value may pass it explicitly.
    pub fn new(conversation_id: impl Into<String>, workspace: impl Into<String>, channel_capacity: usize) -> Self {
        let (event_tx, _) = broadcast::channel(channel_capacity);
        Self {
            conversation_id: Arc::from(conversation_id.into()),
            workspace: Arc::from(workspace.into()),
            status: Arc::new(RwLock::new(None)),
            last_activity: Arc::new(AtomicI64::new(now_ms())),
            event_tx,
            idle_gate: IdleAdmissionGate::new(),
        }
    }

    pub fn idle_gate(&self) -> &IdleAdmissionGate {
        &self.idle_gate
    }

    // ── Read ────────────────────────────────────────────────────────────

    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn status(&self) -> Option<ConversationStatus> {
        *self.status.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn last_activity_at(&self) -> TimestampMs {
        self.last_activity.load(Ordering::Relaxed)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.event_tx.subscribe()
    }

    /// Crate-private accessor for the broadcast sender, exposed so
    /// managers can clone it where a `broadcast::Sender<..>` clone is
    /// needed directly (e.g. passing into an SDK builder). Prefer
    /// `emit` / `emit_finish` / `emit_error` for event emission.
    #[allow(dead_code)]
    pub(crate) fn event_sender(&self) -> broadcast::Sender<AgentStreamEvent> {
        self.event_tx.clone()
    }

    // ── Write (see target §6.4 SM1 "single-writer" invariant) ───────────

    pub fn bump_activity(&self) {
        self.last_activity.store(now_ms(), Ordering::Relaxed);
    }

    /// Transition to `status`. Finished is absorbing — subsequent
    /// transitions from Finished to anything else are no-ops (including
    /// Finished → Finished, which is idempotent).
    pub fn transition_to(&self, status: ConversationStatus) {
        let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
        if matches!(*guard, Some(ConversationStatus::Finished)) {
            // Finished is the absorbing state; ignore further writes.
            return;
        }
        *guard = Some(status);
    }

    /// Force-reset the status so a new turn can emit Finish again.
    /// Only intended for multi-turn agents (e.g. aionrs) where the same
    /// runtime instance handles successive user messages.
    pub fn reset_for_new_turn(&self, status: ConversationStatus) {
        let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(status);
    }

    pub fn emit(&self, event: AgentStreamEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Atomic: set status ← Finished AND broadcast `Finish(session_id)`.
    /// Idempotent in the Finished absorbing state (no-op).
    pub fn emit_finish(&self, session_id: Option<String>) {
        let already_finished = {
            let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
            let was_finished = matches!(*guard, Some(ConversationStatus::Finished));
            if !was_finished {
                *guard = Some(ConversationStatus::Finished);
            }
            was_finished
        };
        if already_finished {
            return;
        }
        let _ = self.event_tx.send(AgentStreamEvent::Finish(FinishEventData {
            session_id,
            ..Default::default()
        }));
    }

    /// Atomic: set status ← Finished AND broadcast `Error { message }`.
    /// Idempotent in the Finished absorbing state (no-op).
    pub fn emit_error(&self, message: impl Into<String>) {
        self.emit_error_data(ErrorEventData::legacy(message, None));
    }

    /// Atomic: set status ← Finished AND broadcast the structured error payload.
    /// Idempotent in the Finished absorbing state (no-op).
    pub fn emit_error_data(&self, data: AgentStreamErrorData) {
        let already_finished = {
            let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
            let was_finished = matches!(*guard, Some(ConversationStatus::Finished));
            if !was_finished {
                *guard = Some(ConversationStatus::Finished);
            }
            was_finished
        };
        if already_finished {
            return;
        }
        let _ = self.event_tx.send(AgentStreamEvent::Error(data));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> AgentRuntime {
        AgentRuntime::new("conv-1", "/tmp/workspace", 8)
    }

    #[tokio::test]
    async fn new_has_no_status_and_current_last_activity() {
        let rt = runtime();
        assert_eq!(rt.conversation_id(), "conv-1");
        assert_eq!(rt.workspace(), "/tmp/workspace");
        assert_eq!(rt.status(), None);
        // last_activity_at should be close to `now_ms()` (within a second).
        let diff = now_ms() - rt.last_activity_at();
        assert!(diff.abs() < 1000);
    }

    #[tokio::test]
    async fn bump_activity_monotonic() {
        let rt = runtime();
        let before = rt.last_activity_at();
        std::thread::sleep(std::time::Duration::from_millis(2));
        rt.bump_activity();
        let after = rt.last_activity_at();
        assert!(after >= before);
    }

    #[tokio::test]
    async fn emit_finish_transitions_and_broadcasts() {
        let rt = runtime();
        let mut rx = rt.subscribe();
        rt.emit_finish(Some("sess-1".into()));
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));
        let ev = rx.recv().await.expect("finish event");
        match ev {
            AgentStreamEvent::Finish(data) => {
                assert_eq!(data.session_id.as_deref(), Some("sess-1"));
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn emit_error_transitions_and_broadcasts() {
        let rt = runtime();
        let mut rx = rt.subscribe();
        rt.emit_error("boom");
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));
        let ev = rx.recv().await.expect("error event");
        match ev {
            AgentStreamEvent::Error(data) => {
                assert_eq!(data.message, "boom");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn emit_finish_is_idempotent_in_finished_state() {
        let rt = runtime();
        let mut rx = rt.subscribe();

        rt.emit_finish(None);
        // Drain the first event.
        let _ = rx.recv().await.unwrap();

        // Second call should be a no-op: status stays Finished, no new
        // broadcast.
        rt.emit_finish(Some("ignored".into()));
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));

        // Nothing else should have landed on the receiver.
        let res = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await;
        assert!(res.is_err(), "expected no additional broadcast, got {res:?}");
    }

    #[tokio::test]
    async fn emit_error_after_finish_is_noop() {
        let rt = runtime();
        let mut rx = rt.subscribe();

        rt.emit_finish(None);
        let _ = rx.recv().await.unwrap();

        rt.emit_error("late error — should be ignored");
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));

        let res = tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn reset_for_new_turn_overrides_finished() {
        let rt = runtime();
        rt.emit_finish(None);
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));

        rt.reset_for_new_turn(ConversationStatus::Running);
        assert_eq!(rt.status(), Some(ConversationStatus::Running));
    }

    #[tokio::test]
    async fn reset_for_new_turn_then_emit_finish_sends_event() {
        let rt = runtime();
        rt.emit_finish(None);
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));

        rt.reset_for_new_turn(ConversationStatus::Running);
        let mut rx = rt.subscribe();
        rt.emit_finish(Some("sess-2".into()));
        assert_eq!(rt.status(), Some(ConversationStatus::Finished));

        let ev = rx.recv().await.expect("finish event after reset");
        match ev {
            AgentStreamEvent::Finish(data) => {
                assert_eq!(data.session_id.as_deref(), Some("sess-2"));
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn idle_stop_claim_drop_preserves_permanent_revocation_and_rejects_late_background_work() {
        // 1) `R09`: Dropping an uncommitted `IdleStopClaimGuard` MUST NEVER clear a
        //    concurrent permanent `revoke()`!
        let gate1 = IdleAdmissionGate::new();
        let claim1 = gate1.try_claim_idle_stop(|| true).expect("claim1 acquired");
        assert!(!gate1.is_revoked(), "ephemeral claim must not flip permanently_revoked");
        assert!(gate1.enter_send().is_none(), "ephemeral claim blocks new sends");

        // Concurrent explicit `kill` permanently revokes `gate1` before `claim1` drops:
        gate1.revoke();
        assert!(gate1.is_revoked());
        drop(claim1);
        assert!(
            gate1.is_revoked(),
            "dropping uncommitted claim MUST NOT overwrite concurrent permanent revocation (R09)"
        );
        assert!(gate1.enter_send().is_none());

        // 2) `R09`: Multi-member team claim where Member A registers late background work
        //    after its initial `try_claim_idle_stop` MUST fail `commit_all_if_valid` and
        //    leave sibling Member B unrevoked and ready to send!
        let gate_a = IdleAdmissionGate::new();
        let gate_b = IdleAdmissionGate::new();
        let claim_a = gate_a.try_claim_idle_stop(|| true).expect("member A claimed");
        // Late event-pump background task registration on Member A before Member B commits:
        gate_a.set_live_background_tasks(1);
        let claim_b = gate_b.try_claim_idle_stop(|| true).expect("member B claimed");

        let mut claims = [claim_a, claim_b];
        assert!(
            !IdleStopClaimGuard::commit_all_if_valid(&mut claims, |_| true),
            "late background task on Member A must invalidate its token and abort whole-team commit (R09)"
        );
        drop(claims);
        assert!(!gate_a.is_revoked());
        assert!(!gate_b.is_revoked());
        assert!(
            gate_b.enter_send().is_some(),
            "cleanly rolled-back sibling Member B must accept sends again"
        );

        // Once background work clears, atomic multi-member commit succeeds and permanently revokes both!
        gate_a.set_live_background_tasks(0);
        let mut claims_ok = [
            gate_a.try_claim_idle_stop(|| true).unwrap(),
            gate_b.try_claim_idle_stop(|| true).unwrap(),
        ];
        assert!(IdleStopClaimGuard::commit_all_if_valid(&mut claims_ok, |_| true));
        assert!(gate_a.is_revoked() && gate_b.is_revoked());
    }
}
