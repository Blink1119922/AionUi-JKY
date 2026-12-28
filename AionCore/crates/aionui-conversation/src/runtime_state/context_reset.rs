use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{ConversationRuntimeState, ConversationRuntimeStateService, TurnClaim};
use crate::ConversationError;

static LAST_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn next_boot_generation() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;
    advance_boot_generation(now)
}

fn advance_boot_generation(minimum: u64) -> u64 {
    LAST_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(minimum.max(last.saturating_add(1)))
        })
        .expect("boot generation update always succeeds")
        .saturating_add(1)
        .max(minimum)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextOperation {
    Reset,
    Retry,
    Skip,
    TeamHandoff,
}

#[derive(Debug)]
pub(super) struct ActiveContextOperation {
    operation: ContextOperation,
    request_id: String,
    pub(super) interrupted: bool,
}

#[derive(Debug)]
pub(crate) struct ContextResetGuard<'a> {
    service: &'a ConversationRuntimeStateService,
    conversation_id: &'a str,
}

pub(crate) struct ContextExclusion<'a> {
    service: &'a ConversationRuntimeStateService,
    conversation_id: &'a str,
}

impl ConversationRuntimeState {
    pub(super) fn check_context_resetting(&self, id: &str) -> Result<(), ConversationError> {
        if self.context_resetting.contains_key(id) {
            return Err(ConversationError::conversation_busy(
                id,
                "A context reset or handoff is in progress.",
            ));
        }
        Ok(())
    }

    pub(super) fn check_context_send(&self, id: &str) -> Result<(), ConversationError> {
        if self.context_resetting.contains_key(id) || self.pending_handoff_first_turn.contains(id) {
            // Cross-session delivery already treats Busy as a reason to keep the message queued.
            return Err(ConversationError::Busy {
                reason: "Wait for the context reset or handoff before sending a message.".into(),
            });
        }
        Ok(())
    }
}

impl ConversationRuntimeStateService {
    pub(crate) fn boot_generation(&self) -> u64 {
        self.boot_generation.load(Ordering::Relaxed)
    }

    pub(crate) fn ensure_boot_generation_above(&self, stored: u64) -> Result<(), ConversationError> {
        if self.boot_generation() <= stored {
            let minimum = stored
                .checked_add(1)
                .ok_or_else(|| ConversationError::internal("Context reset boot generation exhausted"))?;
            self.boot_generation
                .fetch_max(advance_boot_generation(minimum), Ordering::Relaxed);
        }
        Ok(())
    }

    pub(crate) fn begin_context_reset<'a>(
        &'a self,
        id: &'a str,
        operation: ContextOperation,
        request_id: &str,
    ) -> Result<ContextResetGuard<'a>, ConversationError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        if state.shutting_down || state.deleting_conversations.contains(id) {
            return Err(ConversationError::conversation_busy(id, "The conversation is closing."));
        }
        if let Some(active) = state.context_resetting.get(id)
            && active.operation == operation
            && active.request_id == request_id
        {
            return Err(ConversationError::ContextRequestInFlight);
        }
        state.check_context_resetting(id)?;
        if state.active_turns.contains_key(id)
            || state.cancelling_conversations.contains_key(id)
            || state.restarting_conversations.contains(id)
            || state.context_exclusions.contains_key(id)
        {
            return Err(ConversationError::conversation_busy(id, "The conversation is busy."));
        }
        state.context_resetting.insert(
            id.to_owned(),
            ActiveContextOperation {
                operation,
                request_id: request_id.to_owned(),
                interrupted: false,
            },
        );
        Ok(ContextResetGuard {
            service: self,
            conversation_id: id,
        })
    }

    pub(crate) fn check_context_resetting(&self, id: &str) -> Result<(), ConversationError> {
        self.state.lock().map_err(|_| lock_error())?.check_context_resetting(id)
    }

    pub(crate) fn check_context_send(&self, id: &str) -> Result<(), ConversationError> {
        self.state.lock().map_err(|_| lock_error())?.check_context_send(id)
    }

    pub(crate) fn is_context_resetting(&self, id: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.context_resetting.contains_key(id))
    }

    pub(crate) fn set_pending_handoff(&self, id: &str, pending: bool) -> Result<(), ConversationError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        if pending {
            state.pending_handoff_first_turn.insert(id.to_owned());
        } else {
            state.pending_handoff_first_turn.remove(id);
        }
        Ok(())
    }

    pub(crate) fn try_claim_handoff_turn(
        self: &Arc<Self>,
        guard: &ContextResetGuard<'_>,
        turn_id: &str,
    ) -> Result<TurnClaim, ConversationError> {
        self.claim_turn(guard.conversation_id, turn_id, Some(guard))
    }

    pub(crate) fn begin_midturn_delivery<'a>(
        &'a self,
        id: &'a str,
        turn_id: &str,
    ) -> Result<Option<ContextExclusion<'a>>, ConversationError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        state.check_context_send(id)?;
        if state.active_turns.get(id).map(String::as_str) != Some(turn_id)
            || state.cancelling_conversations.get(id) == Some(&true)
        {
            return Ok(None);
        }
        Ok(Some(self.exclude_context_reset(&mut state, id)))
    }

    pub(crate) fn begin_destructive_reset<'a>(
        &'a self,
        id: &'a str,
    ) -> Result<ContextExclusion<'a>, ConversationError> {
        self.begin_exclusion(id)
    }

    pub(crate) fn begin_config_update<'a>(&'a self, id: &'a str) -> Result<ContextExclusion<'a>, ConversationError> {
        self.begin_exclusion(id)
    }

    pub(crate) fn begin_ensure_runtime<'a>(&'a self, id: &'a str) -> Result<ContextExclusion<'a>, ConversationError> {
        self.begin_exclusion(id)
    }

    fn begin_exclusion<'a>(&'a self, id: &'a str) -> Result<ContextExclusion<'a>, ConversationError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        state.check_context_resetting(id)?;
        Ok(self.exclude_context_reset(&mut state, id))
    }

    fn exclude_context_reset<'a>(&'a self, state: &mut ConversationRuntimeState, id: &'a str) -> ContextExclusion<'a> {
        *state.context_exclusions.entry(id.to_owned()).or_default() += 1;
        ContextExclusion {
            service: self,
            conversation_id: id,
        }
    }
}

impl ContextResetGuard<'_> {
    pub(super) fn check_owner(
        &self,
        service: &ConversationRuntimeStateService,
        state: &ConversationRuntimeState,
        id: &str,
    ) -> Result<(), ConversationError> {
        let team_handoff = state
            .context_resetting
            .get(id)
            .is_some_and(|active| active.operation == ContextOperation::TeamHandoff);
        if !std::ptr::eq(service, self.service)
            || self.conversation_id != id
            || (!team_handoff && !state.pending_handoff_first_turn.contains(id))
        {
            return Err(ConversationError::internal(
                "Handoff turn requires an active context reset",
            ));
        }
        self.check_active(state)
    }

    fn check_active(&self, state: &ConversationRuntimeState) -> Result<(), ConversationError> {
        if state.shutting_down
            || state
                .context_resetting
                .get(self.conversation_id)
                .is_none_or(|active| active.interrupted)
        {
            return Err(ConversationError::conversation_busy(
                self.conversation_id,
                "The conversation is closing.",
            ));
        }
        Ok(())
    }

    pub(crate) fn ensure_active(&self) -> Result<(), ConversationError> {
        let state = self.service.state.lock().map_err(|_| lock_error())?;
        self.check_active(&state)
    }

    pub(crate) async fn interrupted(&self) -> ConversationError {
        loop {
            let notified = self.service.release_notify.notified();
            if let Err(error) = self.ensure_active() {
                return error;
            }
            notified.await;
        }
    }
}

impl Drop for ContextResetGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.service.state.lock() {
            state.context_resetting.remove(self.conversation_id);
        }
        self.service.release_notify.notify_waiters();
    }
}

impl Drop for ContextExclusion<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.service.state.lock()
            && let std::collections::hash_map::Entry::Occupied(mut count) =
                state.context_exclusions.entry(self.conversation_id.to_owned())
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
        self.service.release_notify.notify_waiters();
    }
}

fn lock_error() -> ConversationError {
    ConversationError::internal("conversation runtime state lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::ConversationRuntimeStateKind;
    use std::time::Duration;

    #[test]
    fn team_handoff_permit_claims_only_its_owned_turn_without_a_single_chat_marker() {
        let runtime = Arc::new(ConversationRuntimeStateService::default());
        let id = "team-slot";
        let guard = runtime
            .begin_context_reset(id, ContextOperation::TeamHandoff, "team-reset")
            .unwrap();
        assert!(matches!(
            runtime.try_claim_turn(id, "business"),
            Err(ConversationError::Busy { .. })
        ));
        let turn = runtime.try_claim_handoff_turn(&guard, "handoff").unwrap();
        assert!(matches!(
            runtime.try_claim_turn(id, "later"),
            Err(ConversationError::Busy { .. })
        ));
        drop(turn);
        drop(guard);
        assert!(runtime.try_claim_turn(id, "later").is_ok());
    }

    #[test]
    fn context_reset_admission_is_atomic_in_both_directions() {
        let runtime = Arc::new(ConversationRuntimeStateService::default());
        let id = "conversation";
        let begin_reset = || runtime.begin_context_reset(id, ContextOperation::Reset, "reset");
        let expect_busy = |result: Result<(), ConversationError>| {
            assert!(matches!(result, Err(ConversationError::ConversationBusy { .. })));
        };
        let expect_send_busy = |result: Result<(), ConversationError>| {
            assert!(matches!(result, Err(ConversationError::Busy { .. })));
        };
        {
            let reset = begin_reset().unwrap();
            assert!(matches!(begin_reset(), Err(ConversationError::ContextRequestInFlight)));
            expect_busy(
                runtime
                    .begin_context_reset(id, ContextOperation::Reset, "other")
                    .map(drop),
            );
            expect_send_busy(runtime.try_claim_turn(id, "ordinary").map(drop));
            expect_send_busy(runtime.begin_midturn_delivery(id, "ordinary").map(drop));
            expect_busy(runtime.begin_restart(id));
            expect_busy(runtime.begin_destructive_reset(id).map(drop));
            expect_busy(runtime.begin_config_update(id).map(drop));
            expect_busy(runtime.begin_ensure_runtime(id).map(drop));
            let summary = runtime.summary_from_parts(id, None, false, 0, true);
            assert_eq!(summary.state, ConversationRuntimeStateKind::Restarting);
            assert!(!summary.can_send_message);
            runtime.set_pending_handoff(id, true).unwrap();
            let handoff = runtime.try_claim_handoff_turn(&reset, "handoff").unwrap();
            expect_send_busy(runtime.begin_midturn_delivery(id, "handoff").map(drop));
            drop(handoff);
        }
        expect_send_busy(runtime.try_claim_turn(id, "ordinary").map(drop));
        assert!(!runtime.summary_from_parts(id, None, false, 0, true).can_send_message);
        runtime.set_pending_handoff(id, false).unwrap();
        let claim = runtime.try_claim_turn(id, "ordinary").unwrap();
        expect_busy(begin_reset().map(drop));
        let midturn = runtime.begin_midturn_delivery(id, "ordinary").unwrap().unwrap();
        drop(claim);
        expect_busy(begin_reset().map(drop));
        drop(midturn);
        {
            let _reset = runtime.begin_destructive_reset(id).unwrap();
            expect_busy(begin_reset().map(drop));
        }
        {
            let _config = runtime.begin_config_update(id).unwrap();
            expect_busy(begin_reset().map(drop));
        }
        {
            let _ensure = runtime.begin_ensure_runtime(id).unwrap();
            expect_busy(begin_reset().map(drop));
        }
        runtime.begin_restart(id).unwrap();
        expect_busy(begin_reset().map(drop));
        runtime.clear_restarting(id);
        assert!(begin_reset().is_ok());
    }

    #[tokio::test]
    async fn context_reset_wait_releases_on_delete_and_shutdown() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for shutdown in [false, true] {
                let runtime = ConversationRuntimeStateService::default();
                let guard = runtime
                    .begin_context_reset("id", ContextOperation::Reset, "key")
                    .unwrap();
                tokio::join!(guard.interrupted(), async {
                    tokio::task::yield_now().await;
                    if shutdown {
                        runtime.mark_shutting_down();
                    } else {
                        runtime.mark_deleting("id");
                        runtime.clear_deleting("id");
                    }
                });
                assert!(matches!(
                    guard.ensure_active(),
                    Err(ConversationError::ConversationBusy { .. })
                ));
            }
        })
        .await
        .expect("closing must wake a context reset");
    }
}
