use std::time::Duration;

use aionui_api_types::InnerAttemptCount;
use aionui_common::MAX_DELIVERY_ATTEMPTS;
use tokio::time::Instant;

use crate::{runtime_state::ConversationRuntimeStateService, stream_relay::TurnAttemptSummary};

pub(crate) const DISABLE_503_RETRY: &str = "AIONUI_ANTIGRAVITY_DISABLE_503_RETRY";

#[derive(Clone, Copy)]
pub(crate) struct Retry503Policy {
    pub limit: u8,
    pub window: Duration,
    pub first_delay: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryWait {
    Ready,
    Interrupted,
    Expired,
}

impl Retry503Policy {
    pub fn from_env() -> Self {
        Self::from_switch(std::env::var(DISABLE_503_RETRY).ok().as_deref())
    }

    fn from_switch(value: Option<&str>) -> Self {
        let disabled = value
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
        Self {
            limit: if disabled { 1 } else { MAX_DELIVERY_ATTEMPTS },
            window: Duration::from_secs(30),
            first_delay: Duration::from_millis(500),
        }
    }

    pub fn delay(self, consumed: u8) -> Duration {
        (self.first_delay * if consumed <= 1 { 1 } else { 2 }).min(Duration::from_secs(2))
    }

    pub async fn wait(
        self,
        deadline: Instant,
        consumed: u8,
        runtime: &ConversationRuntimeStateService,
        conversation_id: &str,
        turn_id: &str,
    ) -> RetryWait {
        tokio::select! {
            biased;
            _ = runtime.wait_for_retry_interruption(conversation_id, turn_id) => RetryWait::Interrupted,
            _ = tokio::time::sleep_until(deadline) => RetryWait::Expired,
            _ = tokio::time::sleep(self.delay(consumed)) => RetryWait::Ready,
        }
    }
}

pub(crate) fn known_clean_503(summary: &TurnAttemptSummary) -> bool {
    summary.safe_to_auto_replay()
        && !summary.saw_visible_plan
        && !summary.needs_auth
        && summary.terminal_error.as_ref().is_some_and(|error| {
            error.retryable == Some(true)
                && error.code == Some(aionui_api_types::AgentErrorCode::UserLlmProviderGatewayError)
                && error.antigravity_attempt.is_some_and(|attempt| {
                    attempt.transient_503 && matches!(attempt.inner_attempts, InnerAttemptCount::Known(1..))
                })
        })
}

pub(crate) fn consumed_attempts(summary: &TurnAttemptSummary) -> u8 {
    match summary
        .terminal_error
        .as_ref()
        .and_then(|error| error.antigravity_attempt)
        .map(|attempt| attempt.inner_attempts)
    {
        Some(InnerAttemptCount::Known(k)) => k.max(1),
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn antigravity_retry_disable_switch_is_independent_and_case_insensitive() {
        for value in ["1", " true ", "YeS", " ON "] {
            assert_eq!(Retry503Policy::from_switch(Some(value)).limit, 1);
        }
        for value in [None, Some("0"), Some("false"), Some("other")] {
            assert_eq!(Retry503Policy::from_switch(value).limit, MAX_DELIVERY_ATTEMPTS);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn antigravity_backoff_is_exponential_deadline_bounded_and_interruptible() {
        let runtime = Arc::new(ConversationRuntimeStateService::default());
        let _claim = runtime.try_claim_turn("conversation", "turn").unwrap();
        let policy = Retry503Policy::from_switch(None);
        let start = Instant::now();
        assert_eq!(
            policy
                .wait(start + policy.window, 1, &runtime, "conversation", "turn")
                .await,
            RetryWait::Ready
        );
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        assert_eq!(
            policy
                .wait(start + policy.window, 2, &runtime, "conversation", "turn")
                .await,
            RetryWait::Ready
        );
        assert_eq!(start.elapsed(), Duration::from_millis(1500));
        let short_deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            policy.wait(short_deadline, 2, &runtime, "conversation", "turn").await,
            RetryWait::Expired
        );
        assert_eq!(Instant::now(), short_deadline);
        let before_cancel = Instant::now();
        let state = runtime.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            state.mark_cancelling("conversation");
            state.clear_cancelling("conversation");
        });
        assert_eq!(
            policy
                .wait(before_cancel + policy.window, 2, &runtime, "conversation", "turn")
                .await,
            RetryWait::Interrupted
        );
        assert_eq!(before_cancel.elapsed(), Duration::from_millis(5));
    }

    #[test]
    fn antigravity_ledger_retains_budget_across_batches_and_rejects_pending_or_unknown_replay() {
        let runtime = ConversationRuntimeStateService::default();
        let disabled = vec!["already-attempted".into()];
        assert_eq!(runtime.reserve_delivery_attempt("conversation", &disabled, 1, 1), None);
        assert_eq!(runtime.reserve_delivery_attempt("conversation", &disabled, 0, 1), None);
        let first = vec!["prior-message".into()];
        assert_eq!(runtime.reserve_delivery_attempt("conversation", &first, 1, 3), Some(1));
        assert_eq!(runtime.reserve_delivery_attempt("conversation", &first, 0, 3), None);
        runtime.record_delivery_attempts("conversation", &first, 2);
        let merged_batch = vec!["new-message".into(), "prior-message".into()];
        assert_eq!(
            runtime.reserve_delivery_attempt("conversation", &merged_batch, 0, 3),
            Some(2)
        );
        assert_eq!(
            runtime.reserve_delivery_attempt("conversation", &["new-message".into()], 0, 3),
            None
        );
        runtime.acknowledge_delivery("conversation", &merged_batch);
        assert_eq!(runtime.reserve_delivery_attempt("conversation", &first, 0, 3), Some(0));
    }
}
