//! A supervisor lives exactly as long as one Team relay. No worker timers survive a turn.
use crate::{runtime_state::ConversationRuntimeStateService, stream_relay::RelayOutcome};
use aionui_ai_agent::{AgentInstance, AgentSendError, IWorkerTaskManager, TurnActivity};
use aionui_api_types::{TeamTurnActivity, TeamTurnPhase};
use aionui_common::{AgentKillReason, now_ms};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

const TICK: Duration = Duration::from_secs(15);
const DRAIN: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub struct TurnHints {
    pub deliverable_settled: Arc<AtomicBool>,
    pub on_activity: Option<Arc<dyn Fn(Option<TeamTurnActivity>) + Send + Sync>>,
}

fn blocks_silence(a: &TurnActivity, settled_at: Option<Instant>) -> bool {
    a.tool_count > 0 && settled_at.is_none_or(|at| a.latest_external_tool_activity_at.is_some_and(|t| t > at))
}

struct Silence {
    settled_at: Option<Instant>,
    previous: Instant,
    quiet: Duration,
}

impl Silence {
    fn new() -> Self {
        Self {
            settled_at: None,
            previous: Instant::now(),
            quiet: Duration::ZERO,
        }
    }
    fn observe_settlement(&mut self, settled: bool, now: Instant) {
        if settled {
            self.settled_at.get_or_insert(now);
        } else {
            self.settled_at = None;
        }
    }
    fn observe(&mut self, a: &TurnActivity, cancelling: bool, settled: bool) {
        let now = Instant::now();
        self.observe_settlement(settled, now);
        if a.waiting_user || blocks_silence(a, self.settled_at) || cancelling {
            self.quiet = Duration::ZERO;
        } else {
            let elapsed = now.saturating_duration_since(self.previous).min(TICK * 2);
            self.quiet = (self.quiet + elapsed).min(now.saturating_duration_since(a.last_event_at));
        }
        self.previous = now;
    }
    fn expired(&self, limit: u64) -> bool {
        limit > 0 && self.quiet >= Duration::from_secs(limit)
    }
    fn phase(&self, a: &TurnActivity, cancelling: bool, limit: u64) -> Option<TeamTurnActivity> {
        let (phase, age) = if cancelling {
            (TeamTurnPhase::Stopping, Duration::ZERO)
        } else if a.waiting_user {
            (TeamTurnPhase::WaitingUser, a.last_event_at.elapsed())
        } else if let Some(start) = a
            .oldest_tool_at
            .filter(|s| blocks_silence(a, self.settled_at) && s.elapsed() >= Duration::from_secs(60))
        {
            (TeamTurnPhase::ToolRunning, start.elapsed())
        } else if self.quiet >= Duration::from_secs(180) {
            (TeamTurnPhase::Quiet, self.quiet)
        } else {
            return None;
        };
        let since_ms = now_ms().saturating_sub(age.as_millis() as i64);
        let auto_stop_at_ms = (phase == TeamTurnPhase::Quiet && limit != 0)
            .then(|| since_ms.saturating_add(i64::try_from(limit).unwrap_or(i64::MAX).saturating_mul(1000)));
        Some(TeamTurnActivity {
            phase,
            since_ms,
            auto_stop_at_ms,
            tool_count: a.tool_count,
            tool_name: a.tool_name.clone(),
        })
    }
}

fn threshold(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[derive(Clone)]
pub(crate) struct SendFailure(Arc<Mutex<Option<oneshot::Sender<AgentSendError>>>>);
impl SendFailure {
    pub fn channel() -> (Self, oneshot::Receiver<AgentSendError>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(tx)))), rx)
    }
    pub fn send(&self, error: AgentSendError) {
        if let Some(tx) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(error);
        }
    }
}

pub(crate) struct TurnSupervisor<'a> {
    pub hints: Option<&'a TurnHints>,
    pub runtime: &'a ConversationRuntimeStateService,
    pub manager: &'a dyn IWorkerTaskManager,
    pub agent: &'a AgentInstance,
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
}

impl TurnSupervisor<'_> {
    pub async fn guard(&self, relay: impl Future<Output = RelayOutcome>, fallback: SendFailure) -> RelayOutcome {
        let Some(hints) = self.hints.filter(|_| self.agent.as_task().is_antigravity_acp()) else {
            return relay.await;
        };
        let regular = threshold("AIONUI_TURN_SILENCE_TIMEOUT_SECS", 900);
        let settled = threshold("AIONUI_TURN_SILENCE_SETTLED_TIMEOUT_SECS", 300);
        let mut watch = Silence::new();
        let mut phase = None;
        let id = self.conversation_id;
        tokio::pin!(relay);
        loop {
            tokio::select! {
                biased;
                outcome=&mut relay=>return outcome,
                _=tokio::time::sleep(TICK)=>{}
            }
            let delivered = hints.deliverable_settled.load(Ordering::Acquire);
            let Some(a) = self.agent.as_task().turn_activity() else {
                // Missing activity restarts the quiet clock, not the delivery epoch.
                watch.previous = Instant::now();
                watch.quiet = Duration::ZERO;
                watch.observe_settlement(delivered, watch.previous);
                continue;
            };
            let cancelling = self.runtime.is_cancelling(id);
            watch.observe(&a, cancelling, delivered);
            let limit = if watch.settled_at.is_some() { settled } else { regular };
            let update = watch.phase(&a, cancelling, limit);
            // Compare the configured window, not wall-clock rounding on each tick.
            let next = update
                .as_ref()
                .map(|u| (u.phase, (u.phase == TeamTurnPhase::Quiet).then_some(limit)));
            if next != phase {
                phase = next;
                if let Some(publish) = &hints.on_activity {
                    publish(update);
                }
            }
            if !watch.expired(limit) {
                continue;
            }
            let Some(wait) = self.runtime.for_matching_turn(id, self.turn_id, false, || {
                // Recheck after the phase callback, before claiming process teardown.
                let latest = self.agent.as_task().turn_activity()?;
                if latest.last_event_at != a.last_event_at
                    || latest.waiting_user
                    || hints.deliverable_settled.load(Ordering::Acquire) != watch.settled_at.is_some()
                    || blocks_silence(&latest, watch.settled_at)
                {
                    return None;
                }
                self.manager
                    .kill_matching_task_and_wait(id, self.agent, Some(AgentKillReason::TurnStalled))
            }) else {
                continue;
            };
            tracing::warn!(
                last_event = a.last_event,
                open_tools = a.open_tools,
                unanswered_prompts = a.unanswered_prompts,
                quiet_secs = watch.quiet.as_secs(),
                "Team Antigravity turn stalled"
            );
            let deadline = Instant::now() + DRAIN;
            if !matches!(tokio::time::timeout_at(deadline, wait).await, Ok(Ok(()))) {
                tracing::warn!("Stalled turn teardown unconfirmed");
            }
            if let Ok(outcome) = tokio::time::timeout_at(deadline, &mut relay).await {
                return outcome;
            }
            fallback.send(AgentSendError::turn_stalled());
            return relay.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> TurnActivity {
        TurnActivity {
            last_event_at: Instant::now(),
            last_event: "prompt",
            tool_count: 0,
            tool_name: None,
            latest_external_tool_activity_at: None,
            oldest_tool_at: None,
            open_tools: 0,
            waiting_user: false,
            unanswered_prompts: 1,
        }
    }
    #[tokio::test(start_paused = true)]
    async fn phases_have_separate_minimum_ages_and_disabled_quiet_has_no_deadline() {
        let mut a = sample();
        let mut watch = Silence::new();
        a.tool_count = 1;
        a.oldest_tool_at = Some(Instant::now());
        for n in 1..=4 {
            tokio::time::advance(TICK).await;
            watch.observe(&a, false, false);
            assert_eq!(
                watch.phase(&a, false, 900).map(|u| u.phase),
                (n == 4).then_some(TeamTurnPhase::ToolRunning)
            );
        }
        a.waiting_user = true;
        assert_eq!(watch.phase(&a, false, 900).unwrap().phase, TeamTurnPhase::WaitingUser);
        assert_eq!(watch.phase(&a, true, 900).unwrap().phase, TeamTurnPhase::Stopping);
        a = sample();
        for n in 1..=12 {
            tokio::time::advance(TICK).await;
            watch.observe(&a, false, false);
            assert_eq!(watch.phase(&a, false, 900).is_some(), n == 12);
        }
        assert!(watch.phase(&a, false, 0).unwrap().auto_stop_at_ms.is_none());
        let quiet = watch.phase(&a, false, 900).unwrap();
        assert_eq!(quiet.auto_stop_at_ms, Some(quiet.since_ms + 900000));
    }

    #[tokio::test(start_paused = true)]
    async fn only_external_tool_progress_after_settlement_blocks_the_short_timeout() {
        let mut a = sample();
        a.tool_count = 1;
        a.oldest_tool_at = Some(Instant::now());
        a.latest_external_tool_activity_at = a.oldest_tool_at;
        let mut watch = Silence::new();
        for tick in 1..=80 {
            tokio::time::advance(TICK).await;
            if tick <= 2 {
                a.last_event = if tick == 1 { "text" } else { "thought" };
                a.last_event_at = Instant::now();
            }
            watch.observe(&a, false, false);
            assert_eq!(
                watch.phase(&a, false, 900).map(|u| u.phase),
                (tick >= 4).then_some(TeamTurnPhase::ToolRunning)
            );
            assert!(!watch.expired(900));
        }
        watch.observe(&a, false, true);
        a.latest_external_tool_activity_at = Some(Instant::now()); // Equal to settlement is stale.
        for tick in 1..=20 {
            tokio::time::advance(TICK).await;
            watch.observe(&a, false, true);
            assert_eq!(
                watch.phase(&a, false, 300).map(|u| u.phase),
                (tick >= 12).then_some(TeamTurnPhase::Quiet)
            );
            assert_eq!(watch.expired(300), tick == 20);
        }
        a.latest_external_tool_activity_at = Some(Instant::now());
        for _ in 0..25 {
            tokio::time::advance(TICK).await;
            watch.observe(&a, false, true);
            assert_eq!(watch.phase(&a, false, 300).unwrap().phase, TeamTurnPhase::ToolRunning);
            assert!(!watch.expired(300));
        }
        watch.observe(&a, false, false);
        watch.observe(&a, false, true);
        assert!(watch.phase(&a, false, 300).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn observed_silence_obeys_both_limits_and_disable() {
        for (secs, settled) in [(900, false), (300, true)] {
            let mut watch = Silence::new();
            let sample = sample();
            for i in 1..=secs / 15 {
                tokio::time::advance(TICK).await;
                watch.observe(&sample, false, settled);
                assert_eq!(watch.expired(if settled { 300 } else { 900 }), i == secs / 15);
                assert!(!watch.expired(0));
            }
            assert!(watch.expired(300));
        }
    }
    #[tokio::test(start_paused = true)]
    async fn long_tools_waiting_thoughts_cancel_and_suspend_never_stall() {
        let mut watch = Silence::new();
        let mut a = sample();
        for i in 0..1200 {
            tokio::time::advance(TICK).await;
            a.tool_count = usize::from(i < 480);
            a.waiting_user = (480..720).contains(&i);
            if (720..960).contains(&i) {
                a.last_event_at = Instant::now();
                a.last_event = "thought";
            }
            watch.observe(&a, i >= 960, false);
            assert!(!watch.expired(300));
        }
        tokio::time::advance(Duration::from_secs(10800)).await;
        watch.observe(&a, false, false);
        assert_eq!(watch.quiet, Duration::from_secs(30));
        assert!(!watch.expired(300));
    }
}
