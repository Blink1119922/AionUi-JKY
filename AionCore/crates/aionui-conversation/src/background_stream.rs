//! Out-of-turn stream delivery for direct-CLI (Session) conversations.
//!
//! The per-turn [`StreamRelay`] breaks at the turn's Finish — but a claude
//! session keeps talking after that:
//!
//! - **CLI-initiated turns.** When a background task (bash / Task subagent /
//!   workflow) completes, the CLI starts an UNPROMPTED turn to report the result
//!   (live 2026-08-03: BackendBound → tool check → MessageDelta ~30s after the
//!   launch turn ended). With only per-turn relays, that entire report was
//!   dropped: no WebSocket frames, no DB rows — the conversation looked dead.
//! - **Progress-card refreshes.** A background task's card ticks and settles
//!   between turns. Un-persisted settles left the stored row `running` forever,
//!   so the View Steps spinner never stopped after a reload.
//!
//! One watcher per live Session instance closes both gaps. It subscribes to the
//! instance's broadcast channel permanently and acts ONLY while no user turn is
//! active (the per-turn relay owns everything else):
//!
//! - `WorkflowProgress` → forwarded + persisted inline (a card refresh is not a
//!   turn).
//! - Turn content (text / thinking / tool calls / permissions…) → an **orphan
//!   turn**: a standard [`StreamRelay`] with freshly minted msg/turn ids, fed
//!   until the unprompted turn's own Finish. Full parity — segments,
//!   persistence, `turn.completed` — because it IS the normal relay.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aionui_ai_agent::protocol::events::MessageLifecyclePhase;
use aionui_ai_agent::protocol::events::{AgentStreamEvent, WorkflowProgressData};
use aionui_ai_agent::{LagTerminalProbe, SequencedLagTerminalProbe};
use aionui_common::{ErrorChain, normalize_keys_to_snake_case};
use aionui_db::IConversationRepository;
use aionui_realtime::EventBroadcaster;
use serde_json::json;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::runtime_persistence::RuntimePersistenceCoordinator;
use crate::runtime_state::ConversationRuntimeStateService;
use crate::service::ConversationService;
use crate::stream_persistence::StreamPersistenceAdapter;
use crate::stream_relay::StreamRelay;

/// An orphan turn with NO frame for this long is presumed abandoned (a stray
/// content frame with no terminal); the feeder closes and the relay finalizes
/// with what it has, so the watcher can never be wedged forever.
const ORPHAN_TURN_IDLE_MS: u64 = 180_000;

/// How long a `MessageLifecycle{Started}` echo stays armed as "the next
/// agent-started turn serves a user message" before it is presumed lost.
///
/// The design spec's measured data (docs/superpowers/specs/
/// 2026-08-12-midturn-interjection-design.md §6.1, real claude 2.1.226 run)
/// shows `started` firing at the boundary where the message is consumed into a
/// turn, with that turn's content following within seconds (12.24s started →
/// 16.74s assistant text); the pure-text follow-up turn opens immediately after
/// the current turn's `result` (§五 table). 30s is an order of magnitude of
/// headroom over that, while staying far below the minutes a detached exec can
/// run — so a Started whose terminal `completed`/`cancelled` echo was lost
/// (broadcast lag, CLI crash between phases) cannot claim an unrelated
/// background continuation and lock the input box (#758's design intent).
pub(crate) const PENDING_STARTED_TTL: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) struct BackgroundStreamWatcher {
    pub conversation_id: String,
    pub user_id: String,
    pub repo: Arc<dyn IConversationRepository>,
    pub broadcaster: Arc<dyn EventBroadcaster>,
    pub persistence: RuntimePersistenceCoordinator,
    pub runtime_state: Arc<ConversationRuntimeStateService>,
    /// True for non-Session (ACP manager) instances: consume ONLY agent
    /// session titles and leave every other frame to the existing ACP
    /// delivery paths (orphan turns / card refreshes are Session semantics).
    pub title_only: bool,
    /// Expiry for a pending `MessageLifecycle{Started}` (see
    /// [`PENDING_STARTED_TTL`]); injectable so tests can use a short bound.
    pub pending_started_ttl: std::time::Duration,
    /// Monotonic terminal sequence already consumed by this watcher, initialized
    /// from `subscribe_with_sequenced_lag_probe()`'s baseline sequence.
    pub consumed_terminal_seq: Arc<AtomicU64>,
    /// `Weak`-backed sequenced lag terminal probe returning `(seq, event)` for
    /// any terminal strictly newer than `consumed_terminal_seq`.
    pub sequenced_lag_probe: Option<SequencedLagTerminalProbe>,
    /// Hooks notified when an out-of-turn compaction milestone arrives or an
    /// orphan turn finishes with compactions.
    pub compaction_hooks: Arc<std::sync::RwLock<Vec<Arc<dyn aionui_common::OnConversationCompactionObserved>>>>,
}

impl BackgroundStreamWatcher {
    fn note_upstream_terminal(&self, ev: &AgentStreamEvent) {
        let stamped_seq = match ev {
            AgentStreamEvent::Finish(d) => Some(d.runtime_terminal_seq),
            AgentStreamEvent::Error(d) => Some(d.runtime_terminal_seq),
            _ => None,
        };
        if let Some(seq) = stamped_seq {
            if seq > 0 {
                self.consumed_terminal_seq.fetch_max(seq, Ordering::SeqCst);
            } else {
                self.consumed_terminal_seq.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// Can this frame start a CLI-initiated turn on its own?
    /// An out-of-turn Error needs a pending Started receipt within its TTL.
    fn is_orphan_turn_content(ev: &AgentStreamEvent) -> bool {
        matches!(
            ev,
            AgentStreamEvent::Text(_)
                | AgentStreamEvent::Thinking(_)
                | AgentStreamEvent::ToolCall(_)
                | AgentStreamEvent::AcpToolCall(_)
                | AgentStreamEvent::ToolGroup(_)
                | AgentStreamEvent::Plan(_)
                | AgentStreamEvent::Permission(_)
                | AgentStreamEvent::AcpPermission(_)
                | AgentStreamEvent::Ask(_)
        )
        // Deliberately absent: Tips. Tips are OUR pump-side diagnostics, never
        // how a CLI-initiated turn begins (those open with thinking/tool/text) —
        // a stray out-of-turn tip fabricating a whole orphan turn is exactly how
        // the duplicate-terminal ACP_EMPTY_TURN bubble reached the user. A tip
        // INSIDE a running orphan turn still flows: the feeder forwards
        // everything once a turn is open.
    }

    pub async fn run(self, mut rx: broadcast::Receiver<AgentStreamEvent>) {
        info!(
            conversation_id = %self.conversation_id,
            "background stream watcher started"
        );
        // Mid-turn interjection (Task 3): the client_msg_id of the user message
        // the NEXT agent-started turn serves, taken from the most recent
        // `MessageLifecycle{Started}` echo and consumed by exactly one orphan
        // turn (or cleared by the message's Completed/Cancelled echo). The
        // arming instant bounds its lifetime: a Started whose terminal echo was
        // lost must not claim an unrelated later turn (see PENDING_STARTED_TTL).
        let mut pending_user_msg: Option<(String, std::time::Instant)> = None;
        loop {
            let mut ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        conversation_id = %self.conversation_id,
                        lagged = n,
                        "background stream watcher lagged; frames dropped"
                    );
                    continue;
                }
                // Instance torn down (conversation deleted / process replaced).
                Err(broadcast::error::RecvError::Closed) => break,
            };
            // Agent session titles are consumed HERE unconditionally — the
            // active-turn gate below must NOT apply:
            // - claude: the generate_session_title reply lands seconds AFTER the
            //   first turn's Finish (live 2026-08-04: TurnResult 07:21:33 →
            //   title frame 07:21:36) — the per-turn relay is already gone.
            // - ACP agents (pi/omp, live 2026-08-04): session_info_update fires
            //   at session-open (no turn yet) and ~1ms BEFORE the turn's Finish
            //   — racing the relay's exit.
            // The StreamRelay ALSO applies titles (live 2026-08-19, conv
            // a7f2838a: a reply landing 0.6s into an orphan turn — while this
            // watcher's receiver was lent to `run_orphan_turn` — was otherwise
            // lost with the latch already completed). apply_agent_title is
            // guarded (name_source) and idempotent (same-title no-op), so the
            // watcher/relay overlap is never harmful.
            if let AgentStreamEvent::AcpSessionInfo(payload) = &ev {
                if self.runtime_state.is_context_resetting(&self.conversation_id) {
                    continue;
                }
                if let Some(title) = payload
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    if let Err(e) = crate::service::apply_agent_title(
                        &self.repo,
                        &self.broadcaster,
                        &self.user_id,
                        &self.conversation_id,
                        title,
                        "watcher",
                    )
                    .await
                    {
                        warn!(
                            conversation_id = %self.conversation_id,
                            error = %e,
                            "agent session title apply failed (background)"
                        );
                    }
                } else {
                    tracing::debug!(
                        conversation_id = %self.conversation_id,
                        "session info frame without title ignored"
                    );
                }
                continue;
            }
            // Lifecycle echoes are pure bookkeeping, handled BEFORE the
            // active-turn gate: `Started` can race the previous turn claim's
            // release by a frame, and missing it would leave claude's
            // follow-up turn unclaimed. Only Session instances emit these.
            if let AgentStreamEvent::MessageLifecycle(data) = &ev {
                // B5 receipt badge (Task 4): any consumption/terminal echo means
                // the agent TOOK the message — flip its persisted status from
                // "pending" (待接收) to "finish" (已接收) and broadcast
                // message.statusChanged. Guarded to rows currently "pending", so
                // an echo can never touch an ordinary message. Cancelled also
                // counts: claude only cancels an echo it had already started
                // (still-queued messages are unaffected by an interrupt and
                // self-start later — spec §6甲.7).
                if !matches!(data.phase, MessageLifecyclePhase::Queued) {
                    crate::service::apply_message_receipt(
                        &self.repo,
                        &self.broadcaster,
                        &self.user_id,
                        &self.conversation_id,
                        &data.client_msg_id,
                        crate::service::MIDTURN_STATUS_RECEIVED,
                        true,
                    )
                    .await;
                }
                match data.phase {
                    MessageLifecyclePhase::Started => {
                        if let Some((prev, _)) = pending_user_msg.as_ref()
                            && prev != &data.client_msg_id
                        {
                            // A Started should be terminated by its own
                            // Completed/Cancelled before the next one arrives;
                            // an overwrite means that echo was lost or reordered.
                            warn!(
                                conversation_id = %self.conversation_id,
                                prev_client_msg_id = %prev,
                                client_msg_id = %data.client_msg_id,
                                "background stream: pending Started overwritten without a terminal echo"
                            );
                        }
                        pending_user_msg = Some((data.client_msg_id.clone(), std::time::Instant::now()));
                    }
                    MessageLifecyclePhase::Completed | MessageLifecyclePhase::Cancelled => {
                        if pending_user_msg
                            .as_ref()
                            .is_some_and(|(id, _)| id == &data.client_msg_id)
                        {
                            pending_user_msg = None;
                        }
                    }
                    // Not yet consumed into a turn — nothing to correlate.
                    MessageLifecyclePhase::Queued => {}
                }
                continue;
            }
            // Title-only watchers (ACP manager instances) stop here: orphan
            // turns and card refreshes are Session-instance semantics.
            if self.title_only {
                continue;
            }
            // While a user turn is active its own relay owns the stream.
            if self.runtime_state.active_turn_id_for(&self.conversation_id).is_some() {
                self.note_upstream_terminal(&ev);
                continue;
            }
            // Use the same instant for routing an Error and claiming its turn.
            let routed_at = std::time::Instant::now();
            match &mut ev {
                AgentStreamEvent::WorkflowProgress(data) => self.handle_card_refresh(data).await,
                // Config snapshots / mode confirmations arriving BETWEEN turns. These are
                // exactly the frames that carry "the switch actually took effect" for the
                // backends that apply one only from the next turn, plus an agent's own
                // autonomous mode change — and by then no relay exists to carry them.
                // Dropping them left the picker showing a mode the agent was not in.
                AgentStreamEvent::AcpConfigOption(_) | AgentStreamEvent::AcpModeInfo(_) => {
                    self.forward_out_of_turn_frame(&ev)
                }
                AgentStreamEvent::ContextCompacted(_) => {
                    self.notify_compaction_observed(1).await;
                }
                ev_ref
                    if Self::is_orphan_turn_content(ev_ref)
                        || (matches!(ev_ref, AgentStreamEvent::Error(_))
                            && pending_user_msg.as_ref().is_some_and(|(_, armed_at)| {
                                routed_at.duration_since(*armed_at) <= self.pending_started_ttl
                            })) =>
                {
                    // A serving turn's first frame follows its Started within
                    // seconds (spec §6.1); anything armed longer than the TTL
                    // is a leftover from a lost terminal echo and must not
                    // claim this (unrelated) turn.
                    let serving_client_msg_id = pending_user_msg.take().and_then(|(id, armed_at)| {
                        let armed_for = routed_at.duration_since(armed_at);
                        if armed_for <= self.pending_started_ttl {
                            Some(id)
                        } else {
                            warn!(
                                conversation_id = %self.conversation_id,
                                client_msg_id = %id,
                                armed_for_ms = armed_for.as_millis() as u64,
                                "background stream: stale pending Started discarded (terminal echo lost)"
                            );
                            None
                        }
                    });
                    self.run_orphan_turn(ev.clone(), &mut rx, serving_client_msg_id).await;
                }
                AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_) => {
                    self.note_upstream_terminal(&ev);
                    if let AgentStreamEvent::Error(err) = &ev {
                        info!(
                            conversation_id = %self.conversation_id,
                            code = ?err.code,
                            "background stream: dropped unclaimed out-of-turn Error without opening orphan turn"
                        );
                    }
                }
                // Start strays, usage (the pump broadcasts usage itself),
                // internal signals — nothing to deliver.
                _ => {}
            }
        }
        info!(
            conversation_id = %self.conversation_id,
            "background stream watcher stopped (stream closed)"
        );
    }

    /// A between-turns card refresh: forward the two frames the frontend already
    /// renders, and persist them so a reload shows the truth (the un-persisted
    /// settle was exactly the "View Steps spinner never ends" bug).
    async fn handle_card_refresh(&self, data: &mut WorkflowProgressData) {
        let mut adapter = StreamPersistenceAdapter::new(
            self.user_id.clone(),
            self.conversation_id.clone(),
            String::new(),
            self.repo.clone(),
            Some(self.persistence.clone()),
        );
        if data.settle_only {
            // A post-resume settle may refer to an internal task that never had a card.
            if !adapter.settle_tool_call_if_present(&mut data.card).await {
                return;
            }
        } else {
            adapter.persist_tool_call(&mut data.card).await;
            if !data.agents.is_empty() {
                adapter.persist_tool_group(&mut data.agents).await;
            }
        }
        self.forward_card_frames(data);
    }

    fn forward_card_frames(&self, data: &WorkflowProgressData) {
        for (kind, msg_id, body) in [
            ("tool_call", data.card.call_id.clone(), serde_json::to_value(&data.card)),
            (
                "tool_group",
                data.agents.first().map(|a| a.call_id.clone()).unwrap_or_default(),
                serde_json::to_value(&data.agents),
            ),
        ] {
            // A background-task card has no roster; an empty tool_group would
            // persist a junk row under a minted id.
            if kind == "tool_group" && data.agents.is_empty() {
                continue;
            }
            let mut body = match body {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %ErrorChain(&e), kind, "background stream: serialize failed");
                    continue;
                }
            };
            normalize_keys_to_snake_case(&mut body);
            self.broadcaster.broadcast(aionui_api_types::WebSocketMessage::new(
                "message.stream",
                json!({
                    "conversation_id": self.conversation_id,
                    "user_id": self.user_id,
                    "msg_id": msg_id,
                    "turn_id": "",
                    "type": kind,
                    "created_at": crate::stream_persistence::frame_created_at(kind, &body),
                    "data": body,
                    "hidden": false,
                }),
            ));
        }
    }

    /// Forward an out-of-turn frame to the frontend, projected EXACTLY as the per-turn
    /// relay would project it (`type`/`data` read off the event's own serde tag, keys
    /// normalized to snake_case — see `StreamRelay::forward_to_websocket_with_msg_id`),
    /// so the frontend cannot tell which path delivered it.
    ///
    /// `msg_id`/`turn_id` are empty: a config snapshot belongs to no message and no
    /// turn — that is precisely why it has no relay to ride.
    fn forward_out_of_turn_frame(&self, ev: &AgentStreamEvent) {
        let mut event_data = match serde_json::to_value(ev) {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %ErrorChain(&e), "background stream: out-of-turn frame serialize failed");
                return;
            }
        };
        normalize_keys_to_snake_case(&mut event_data);
        self.broadcaster.broadcast(aionui_api_types::WebSocketMessage::new(
            "message.stream",
            json!({
                "conversation_id": self.conversation_id,
                "user_id": self.user_id,
                "msg_id": "",
                "turn_id": "",
                "type": event_data.get("type").cloned().unwrap_or(json!("unknown")),
                "data": event_data.get("data").cloned().unwrap_or(json!({})),
                "hidden": false,
            }),
        ));
    }

    /// Run a CLI-initiated turn through a REGULAR relay so it gets everything a
    /// user turn gets: WS forwarding, text segments, persistence, and the
    /// `turn.completed` bookkeeping (the relay's default `complete_turn`).
    async fn run_orphan_turn(
        &self,
        first: AgentStreamEvent,
        rx: &mut broadcast::Receiver<AgentStreamEvent>,
        serving_client_msg_id: Option<String>,
    ) {
        let msg_id = ConversationService::mint_msg_id();
        let turn_id = ConversationService::mint_turn_id();
        // Claim ONLY when this agent-started turn serves a user message (claude
        // opens a follow-up turn for a mid-turn message it could not fold into the
        // running one — design spec §6甲.2). A pure background continuation (a
        // detached exec still streaming) must NOT be claimed: #758's whole point is
        // that the user keeps working while it runs.
        //
        // Bind by name — `let _ = …` would drop the claim immediately.
        let _agent_claim = serving_client_msg_id
            .is_some()
            .then(|| self.runtime_state.claim_for_agent_turn(&self.conversation_id, &turn_id))
            .flatten();
        info!(
            conversation_id = %self.conversation_id,
            turn_id = %turn_id,
            first_frame = frame_kind(&first),
            serving_client_msg_id = serving_client_msg_id.as_deref(),
            claimed = _agent_claim.is_some(),
            "background stream: CLI-initiated turn started"
        );
        let mut relay = StreamRelay::new(
            self.conversation_id.clone(),
            msg_id,
            turn_id.clone(),
            self.user_id.clone(),
            self.repo.clone(),
            self.broadcaster.clone(),
        )
        .with_runtime_state(Arc::clone(&self.runtime_state))
        .with_persistence(self.persistence.clone());
        if let Some(seq_probe) = self.sequenced_lag_probe.as_ref() {
            let relay_floor = Arc::new(AtomicU64::new(self.consumed_terminal_seq.load(Ordering::SeqCst)));
            let upstream_watermark = Arc::clone(&self.consumed_terminal_seq);
            let seq_probe = Arc::clone(seq_probe);
            let relay_probe: LagTerminalProbe = Arc::new(move || {
                let min_seq = relay_floor.load(Ordering::SeqCst);
                seq_probe(min_seq).map(|(seq, ev)| {
                    relay_floor.fetch_max(seq, Ordering::SeqCst);
                    upstream_watermark.fetch_max(seq, Ordering::SeqCst);
                    ev
                })
            });
            relay = relay.with_lag_terminal_probe(relay_probe);
        }

        let (feed_tx, feed_rx) = broadcast::channel::<AgentStreamEvent>(4_096);
        let mut relay_task = tokio::spawn(relay.consume(feed_rx));
        self.note_upstream_terminal(&first);
        let _ = feed_tx.send(first);

        let idle = std::time::Duration::from_millis(ORPHAN_TURN_IDLE_MS);
        let outcome = loop {
            tokio::select! {
                joined = &mut relay_task => break joined,
                next = tokio::time::timeout(idle, rx.recv()) => match next {
                    Ok(Ok(ev)) => {
                        self.note_upstream_terminal(&ev);
                        // A user turn starting mid-orphan-turn takes the stream
                        // over; stop feeding so two relays never double-process.
                        // Our OWN claim (an agent turn serving a user message)
                        // must not trip this — only a FOREIGN turn id counts.
                        if self
                            .runtime_state
                            .active_turn_id_for(&self.conversation_id)
                            .is_some_and(|active| active != turn_id)
                        {
                            warn!(
                                conversation_id = %self.conversation_id,
                                turn_id = %turn_id,
                                "background stream: user turn started mid CLI-initiated turn; closing orphan feed"
                            );
                            drop(feed_tx);
                            break relay_task.await;
                        }
                        let _ = feed_tx.send(ev);
                    }
                    // Source closed (instance torn down) or idle too long: close
                    // the feed so the relay finalizes with what it has.
                    Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => {
                        drop(feed_tx);
                        break relay_task.await;
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                        warn!(lagged = n, "background stream: orphan turn feed lagged");
                        let mut saw_terminal = false;
                        let mut close_feed = false;
                        loop {
                            match rx.try_recv() {
                                Ok(ev) => {
                                    if matches!(ev, AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_)) {
                                        self.note_upstream_terminal(&ev);
                                        saw_terminal = true;
                                    }
                                    if self
                                        .runtime_state
                                        .active_turn_id_for(&self.conversation_id)
                                        .is_some_and(|active| active != turn_id)
                                    {
                                        warn!(
                                            conversation_id = %self.conversation_id,
                                            turn_id = %turn_id,
                                            "background stream: user turn started mid CLI-initiated turn; closing orphan feed"
                                        );
                                        close_feed = true;
                                        break;
                                    }
                                    let _ = feed_tx.send(ev);
                                }
                                Err(broadcast::error::TryRecvError::Lagged(more)) => {
                                    warn!(lagged = more, "background stream: orphan turn feed lagged again while draining");
                                }
                                Err(broadcast::error::TryRecvError::Empty) => {
                                    if !saw_terminal
                                        && let Some(seq_probe) = self.sequenced_lag_probe.as_ref()
                                        && let Some((seq, recovered)) =
                                            seq_probe(self.consumed_terminal_seq.load(Ordering::SeqCst))
                                        && matches!(recovered, AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_))
                                    {
                                        self.consumed_terminal_seq.fetch_max(seq, Ordering::SeqCst);
                                        info!(
                                            conversation_id = %self.conversation_id,
                                            turn_id = %turn_id,
                                            recovered_seq = seq,
                                            "background stream: orphan turn recovered terminal dropped during broadcast lag"
                                        );
                                        let _ = feed_tx.send(recovered);
                                    }
                                    break;
                                }
                                Err(broadcast::error::TryRecvError::Closed) => {
                                    if !saw_terminal
                                        && let Some(seq_probe) = self.sequenced_lag_probe.as_ref()
                                        && let Some((seq, recovered)) =
                                            seq_probe(self.consumed_terminal_seq.load(Ordering::SeqCst))
                                        && matches!(recovered, AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_))
                                    {
                                        self.consumed_terminal_seq.fetch_max(seq, Ordering::SeqCst);
                                        let _ = feed_tx.send(recovered);
                                    }
                                    close_feed = true;
                                    break;
                                }
                            }
                        }
                        if close_feed {
                            drop(feed_tx);
                            break relay_task.await;
                        }
                        continue;
                    }
                },
            }
        };
        match outcome {
            Ok(outcome) => {
                if outcome.attempt.compaction_count > 0 {
                    self.notify_compaction_observed(outcome.attempt.compaction_count).await;
                }
                info!(
                    conversation_id = %self.conversation_id,
                    turn_id = %turn_id,
                    terminal = ?outcome.terminal,
                    "background stream: CLI-initiated turn finished"
                );
            }
            Err(e) => warn!(
                conversation_id = %self.conversation_id,
                turn_id = %turn_id,
                error = %e,
                "background stream: orphan relay task failed"
            ),
        }
    }

    async fn notify_compaction_observed(&self, compaction_delta: u64) {
        let hooks = self
            .compaction_hooks
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        for hook in hooks {
            hook.on_compaction_observed(&self.user_id, &self.conversation_id, compaction_delta)
                .await;
        }
    }
}

fn frame_kind(ev: &AgentStreamEvent) -> &'static str {
    match ev {
        AgentStreamEvent::Text(_) => "text",
        AgentStreamEvent::Thinking(_) => "thinking",
        AgentStreamEvent::ToolCall(_) => "tool_call",
        AgentStreamEvent::AcpToolCall(_) => "acp_tool_call",
        AgentStreamEvent::ToolGroup(_) => "tool_group",
        AgentStreamEvent::Plan(_) => "plan",
        AgentStreamEvent::Permission(_) => "permission",
        AgentStreamEvent::AcpPermission(_) => "acp_permission",
        AgentStreamEvent::Ask(_) => "ask",
        AgentStreamEvent::Tips(_) => "tips",
        AgentStreamEvent::Error(_) => "error",
        _ => "other",
    }
}

/// Handle for one spawned watcher, used to detect instance replacement.
pub(crate) struct BackgroundWatcherHandle {
    pub instance_ptr: usize,
    pub join: tokio::task::JoinHandle<()>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_ai_agent::protocol::events::tool_call::{
        ToolCallEventData, ToolCallStatus, ToolGroupEntry, ToolGroupStatus,
    };
    use aionui_ai_agent::protocol::events::{ErrorEventData, FinishEventData, MessageLifecycleData, TextEventData};
    use aionui_common::now_ms;
    use aionui_db::models::ConversationRow;
    use aionui_db::{
        IConversationRepository, IUserRepository, SqliteConversationRepository, SqliteUserRepository,
        init_database_memory,
    };

    struct Rig {
        user_id: String,
        repo: Arc<SqliteConversationRepository>,
        pool: sqlx::SqlitePool,
        bus: Arc<aionui_realtime::BroadcastEventBus>,
        runtime_state: Arc<ConversationRuntimeStateService>,
        consumed_terminal_seq: Arc<AtomicU64>,
        tx: broadcast::Sender<AgentStreamEvent>,
        _watcher: tokio::task::JoinHandle<()>,
    }

    async fn rig() -> Rig {
        rig_with_opts(false, PENDING_STARTED_TTL).await
    }

    async fn rig_with(title_only: bool) -> Rig {
        rig_with_opts(title_only, PENDING_STARTED_TTL).await
    }

    async fn rig_with_opts(title_only: bool, pending_started_ttl: std::time::Duration) -> Rig {
        let db = init_database_memory().await.unwrap();
        let user_repo = SqliteUserRepository::new(db.pool().clone());
        let user = user_repo.create_user("user-1", "hash").await.unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        repo.create(&ConversationRow {
            id: "conv-1".into(),
            user_id: user.id.clone(),
            name: "test".into(),
            r#type: "claude".into(),
            extra: "{}".into(),
            model: None,
            status: Some("running".into()),
            source: Some("aionui".into()),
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
        let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(64));
        let runtime_state = Arc::new(ConversationRuntimeStateService::default());
        let (tx, _) = broadcast::channel(64);
        let consumed_terminal_seq = Arc::new(AtomicU64::new(0));
        let watcher = BackgroundStreamWatcher {
            conversation_id: "conv-1".into(),
            user_id: user.id.clone(),
            repo: repo.clone(),
            broadcaster: bus.clone(),
            persistence: RuntimePersistenceCoordinator::new(Arc::clone(&runtime_state)),
            runtime_state: Arc::clone(&runtime_state),
            title_only,
            pending_started_ttl,
            consumed_terminal_seq: Arc::clone(&consumed_terminal_seq),
            sequenced_lag_probe: None,
            compaction_hooks: Arc::new(std::sync::RwLock::new(Vec::new())),
        };
        let handle = tokio::spawn(watcher.run(tx.subscribe()));
        Rig {
            user_id: user.id,
            repo,
            pool: db.pool().clone(),
            bus,
            runtime_state,
            consumed_terminal_seq,
            tx,
            _watcher: handle,
        }
    }

    async fn message_rows(repo: &SqliteConversationRepository, user_id: &str) -> Vec<aionui_db::models::MessageRow> {
        repo.list_messages_page(
            user_id,
            "conv-1",
            &aionui_db::MessagePageParams {
                limit: 100,
                direction: aionui_db::MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap()
        .items
    }

    async fn rows_of_type(rig: &Rig, ty: &str) -> Vec<aionui_db::models::MessageRow> {
        message_rows(&rig.repo, &rig.user_id)
            .await
            .into_iter()
            .filter(|m| m.r#type == ty)
            .collect()
    }

    /// Poll until `check` yields Some or ~2s passes.
    async fn eventually<T>(mut check: impl AsyncFnMut() -> Option<T>) -> Option<T> {
        for _ in 0..40 {
            if let Some(v) = check().await {
                return Some(v);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        None
    }

    fn settled_card_with(call_id: &str, status: ToolCallStatus) -> AgentStreamEvent {
        AgentStreamEvent::WorkflowProgress(WorkflowProgressData {
            card: ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: call_id.into(),
                name: "Bash".into(),
                args: serde_json::json!({"command": "sleep 30"}),
                status,
                input: None,
                output: None,
                description: Some("sleep 30 · bg task b1 · 00:01".into()),
                parent_call_id: None,
            },
            agents: vec![],
            settle_only: false,
        })
    }

    fn settled_card() -> AgentStreamEvent {
        AgentStreamEvent::WorkflowProgress(WorkflowProgressData {
            card: ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: "toolu_bg".into(),
                name: "Bash".into(),
                args: serde_json::json!({"command": "sleep 30"}),
                status: ToolCallStatus::Completed,
                input: None,
                output: None,
                description: Some("sleep 30 · bg task b1 · 00:30".into()),
                parent_call_id: None,
            },
            agents: vec![ToolGroupEntry {
                started_at: None,
                completed_at: None,
                call_id: "toolu_bg:1".into(),
                name: "run:A".into(),
                status: ToolGroupStatus::Success,
                description: None,
            }],
            settle_only: false,
        })
    }

    #[tokio::test]
    async fn background_stream_card_refresh_preserves_authoritative_times() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        let mut frozen = Vec::new();
        for attempt in 0..2 {
            rig.tx.send(settled_card()).unwrap();
            for kind in ["tool_call", "tool_group"] {
                let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let event = ws.recv().await.unwrap();
                        if event.name == "message.stream" && event.data["type"] == kind {
                            break event.data;
                        }
                    }
                })
                .await
                .unwrap();
                let rows = rows_of_type(&rig, kind).await;
                assert_eq!(rows.len(), 1);
                let row = &rows[0];
                let stored: serde_json::Value = serde_json::from_str(&row.content).unwrap();
                assert_eq!(frame["created_at"], row.created_at);
                assert_eq!(frame["data"], stored);
                let body = if kind == "tool_group" { &stored[0] } else { &stored };
                assert_eq!(body["started_at"], row.created_at);
                assert!(body["completed_at"].as_i64().unwrap() >= row.created_at);
                if attempt == 0 {
                    frozen.push(stored);
                } else {
                    assert_eq!(stored, frozen.remove(0));
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// The spinner bug: an out-of-turn card settle used to reach only the live
    /// WebSocket. After a reload the stored row still said `running`, so the
    /// View Steps spinner never ended. The watcher must PERSIST the settle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn out_of_turn_card_settle_is_persisted_and_forwarded() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        rig.tx.send(settled_card()).unwrap();

        let row = eventually(async || {
            rows_of_type(&rig, "tool_call")
                .await
                .into_iter()
                .find(|m| m.id == "toolu_bg")
        })
        .await
        .expect("the settled card must be persisted");
        assert_eq!(row.status.as_deref(), Some("finish"), "settled → finish, spinner ends");
        assert!(row.content.contains("00:30"), "latest headline stored: {}", row.content);

        let group = rows_of_type(&rig, "tool_group").await;
        assert_eq!(group.len(), 1, "agent rows persisted too");
        assert_eq!(group[0].id, "toolu_bg:1");
        assert_eq!(group[0].status.as_deref(), Some("finish"));

        // And the live view got both frames.
        let mut kinds = Vec::new();
        while let Ok(evt) = ws.try_recv() {
            if evt.name == "message.stream" {
                kinds.push(evt.data["type"].as_str().unwrap_or("").to_owned());
            }
        }
        assert!(kinds.contains(&"tool_call".to_owned()), "got {kinds:?}");
        assert!(kinds.contains(&"tool_group".to_owned()), "got {kinds:?}");
    }

    /// The dead-conversation bug: after a background task completes, the CLI
    /// starts an unprompted turn to report the result — previously dropped
    /// wholesale. The watcher must run it through a REAL relay: text persisted,
    /// forwarded, and the turn completed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_initiated_turn_is_delivered_persisted_and_completed() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "BG_DONE — the sleep finished.".into(),
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();

        let row = eventually(async || rows_of_type(&rig, "text").await.into_iter().next())
            .await
            .expect("the report text must be persisted");
        assert!(row.content.contains("BG_DONE"), "stored: {}", row.content);

        // Live view saw the content, and the turn was properly closed out.
        let mut saw_content = false;
        let mut saw_completed = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !(saw_content && saw_completed) {
            match tokio::time::timeout(std::time::Duration::from_millis(200), ws.recv()).await {
                Ok(Ok(evt)) => {
                    saw_content |= evt.name == "message.stream" && evt.data["type"] == "content";
                    saw_completed |= evt.name == "turn.completed";
                }
                _ => break,
            }
        }
        assert!(saw_content, "the report streams to the live view");
        assert!(saw_completed, "the orphan turn is book-kept like a real turn");
    }

    /// A `settle_only` frame updates an EXISTING row and forwards; for an
    /// unknown row it is dropped silently — never inserted, never forwarded
    /// (the same unknown-terminal shape fires for workflow-internal refs that
    /// never had a row; inserting would conjure junk cards).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settle_only_updates_existing_rows_and_drops_unknown_ones() {
        let rig = rig().await;
        // Seed a live card row the normal way.
        rig.tx
            .send(settled_card_with("toolu_seed", ToolCallStatus::Running))
            .unwrap();
        eventually(async || {
            rows_of_type(&rig, "tool_call")
                .await
                .into_iter()
                .find(|m| m.id == "toolu_seed" && m.status.as_deref() == Some("work"))
        })
        .await
        .expect("seed row persisted as running");

        let mut ws = rig.bus.subscribe();
        // Status-only settle for the seeded row…
        rig.tx
            .send(AgentStreamEvent::WorkflowProgress(WorkflowProgressData {
                card: ToolCallEventData {
                    started_at: None,
                    completed_at: None,
                    call_id: "toolu_seed".into(),
                    name: String::new(),
                    args: serde_json::Value::Null,
                    status: ToolCallStatus::Canceled,
                    input: None,
                    output: None,
                    description: None,
                    parent_call_id: None,
                },
                agents: vec![],
                settle_only: true,
            }))
            .unwrap();
        // …and one for a row that never existed.
        rig.tx
            .send(AgentStreamEvent::WorkflowProgress(WorkflowProgressData {
                card: ToolCallEventData {
                    started_at: None,
                    completed_at: None,
                    call_id: "toolu_ghost".into(),
                    name: String::new(),
                    args: serde_json::Value::Null,
                    status: ToolCallStatus::Canceled,
                    input: None,
                    output: None,
                    description: None,
                    parent_call_id: None,
                },
                agents: vec![],
                settle_only: true,
            }))
            .unwrap();

        let row = eventually(async || {
            rows_of_type(&rig, "tool_call")
                .await
                .into_iter()
                .find(|m| m.id == "toolu_seed" && m.status.as_deref() == Some("finish"))
        })
        .await
        .expect("the existing row must settle to finish");
        // Merge-patch kept the row's own identity: name survives a status-only frame.
        assert!(row.content.contains("\"name\":\"Bash\""), "name kept: {}", row.content);

        // The ghost never materialized — no row, no WS frame.
        assert!(
            !rows_of_type(&rig, "tool_call")
                .await
                .iter()
                .any(|m| m.id == "toolu_ghost"),
            "a settle-only frame must never insert"
        );
        let mut ghost_forwarded = false;
        while let Ok(evt) = ws.try_recv() {
            if evt.name == "message.stream" && evt.data["data"]["call_id"] == "toolu_ghost" {
                ghost_forwarded = true;
            }
        }
        assert!(
            !ghost_forwarded,
            "a settle-only frame for an unknown row must not reach the UI"
        );
    }

    /// Mid-turn interjection (Task 3): claude opens a follow-up turn for a
    /// queued user message and announces it with `MessageLifecycle{Started}`.
    /// That turn SERVES a user message, so the watcher must claim it — the UI
    /// keeps showing `running` instead of flashing idle while the answer
    /// streams — and release the claim when the turn finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn agent_turn_serving_a_user_message_is_claimed() {
        let rig = rig().await;
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "cmsg-1".into(),
                phase: MessageLifecyclePhase::Started,
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "answer to the interjected message".into(),
            }))
            .unwrap();

        // The orphan turn must hold the conversation claim while it streams.
        let turn = eventually(async || rig.runtime_state.active_turn_id_for("conv-1"))
            .await
            .expect("agent-started turn serving a user message must be claimed");
        assert!(!turn.is_empty());

        // …and release it once the turn ends.
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();
        eventually(async || (!rig.runtime_state.is_claimed("conv-1")).then_some(()))
            .await
            .expect("the claim must be released after the turn finished");
    }

    async fn arm_midturn_started(rig: &Rig) {
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "cmsg-1".into(),
                phase: MessageLifecyclePhase::Started,
            }))
            .unwrap();
        // The watcher broadcasts this only after it has processed the Started echo.
        rig.tx
            .send(AgentStreamEvent::AcpModeInfo(
                serde_json::json!({"current_mode_id": "plan"}),
            ))
            .unwrap();
        let forwarded = tokio::time::timeout(std::time::Duration::from_secs(2), ws.recv())
            .await
            .expect("the watcher must process the mode frame")
            .unwrap();
        assert_eq!(forwarded.data["type"], "acp_mode_info");
        assert_eq!(forwarded.data["turn_id"], "");
    }

    fn send_error(rig: &Rig, message: &str, seq: u64) {
        let mut error = ErrorEventData::legacy(message, None);
        error.runtime_terminal_seq = seq;
        rig.tx.send(AgentStreamEvent::Error(error)).unwrap();
    }

    async fn drain_after_error(rig: Rig, terminal_seq: u64) -> Vec<aionui_db::models::MessageRow> {
        drop(rig.tx);
        tokio::time::timeout(std::time::Duration::from_secs(2), rig._watcher)
            .await
            .expect("the watcher must drain the stream after it closes")
            .unwrap();
        assert_eq!(rig.consumed_terminal_seq.load(Ordering::SeqCst), terminal_seq);
        assert!(!rig.runtime_state.is_claimed("conv-1"));
        message_rows(&rig.repo, &rig.user_id).await
    }

    #[tokio::test]
    async fn unclaimed_out_of_turn_error_dropped_with_seq_advance() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        send_error(&rig, "unclaimed worker error", 2);

        let rows = drain_after_error(rig, 2).await;
        assert!(rows.is_empty(), "an unclaimed error must not persist a message");
        assert!(ws.try_recv().is_err(), "an unclaimed error must not start a relay");
    }

    #[tokio::test]
    async fn armed_midturn_started_claims_error_first_frame() {
        let rig = rig_with_opts(false, std::time::Duration::from_millis(500)).await;
        arm_midturn_started(&rig).await;
        let mut ws = rig.bus.subscribe();
        // Hold the sole SQLite connection so the relay cannot finish before
        // we observe the claim on the forwarded Error frame.
        let connection = rig.pool.acquire().await.unwrap();
        send_error(&rig, "interjection failed before output", 1);
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), ws.recv())
            .await
            .expect("the armed error must be forwarded")
            .unwrap();
        assert_eq!(error.data["type"], "error");
        let turn_id = error.data["turn_id"].as_str().filter(|id| !id.is_empty());
        assert!(turn_id.is_some(), "the first error must have a turn id");
        assert_eq!(rig.runtime_state.active_turn_id_for("conv-1").as_deref(), turn_id);
        drop(connection);

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rig.runtime_state.wait_until_unclaimed("conv-1"),
        )
        .await
        .expect("the error must release the claim");
        // A second error without another Started cannot use the same receipt.
        send_error(&rig, "unrelated second error", 2);
        let rows = drain_after_error(rig, 2).await;
        assert_eq!(rows.len(), 1, "only the claimed error should be persisted");
        assert_eq!(rows[0].r#type, "tips");
        assert!(rows[0].content.contains("interjection failed before output"));
    }

    #[tokio::test]
    async fn expired_midturn_started_drops_out_of_turn_error() {
        let ttl = std::time::Duration::from_millis(30);
        let rig = rig_with_opts(false, ttl).await;
        arm_midturn_started(&rig).await;
        let mut ws = rig.bus.subscribe();
        tokio::time::sleep(ttl + std::time::Duration::from_millis(5)).await;
        send_error(&rig, "worker error after the receipt expired", 1);

        let rows = drain_after_error(rig, 1).await;
        assert!(rows.is_empty(), "an expired Started must not cause an error card");
        assert!(
            ws.try_recv().is_err(),
            "an expired Started must not open an orphan turn"
        );
    }

    /// B5 receipt badge (Task 4): a `MessageLifecycle{Started}` echo for a
    /// mid-turn user message flips its persisted status "pending" → "finish"
    /// and broadcasts `message.statusChanged`, so the 待接收 badge resolves.
    /// A second echo (Completed) or an echo for an unknown/ordinary message
    /// must not produce further updates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lifecycle_started_flips_pending_user_message_and_broadcasts() {
        let rig = rig().await;
        // Seed the mid-turn user row exactly as deliver_midturn_message writes it.
        rig.repo
            .insert_message(
                &rig.user_id,
                &aionui_db::models::MessageRow {
                    id: "um-1".into(),
                    conversation_id: "conv-1".into(),
                    msg_id: Some("um-1".into()),
                    r#type: "text".into(),
                    content: serde_json::json!({"content": "mid-turn interjection"}).to_string(),
                    position: Some("right".into()),
                    status: Some("pending".into()),
                    hidden: false,
                    created_at: now_ms(),
                    backend_turn_id: None,
                },
            )
            .await
            .unwrap();
        // An ordinary (finish) user row an echo must never touch.
        rig.repo
            .insert_message(
                &rig.user_id,
                &aionui_db::models::MessageRow {
                    id: "um-2".into(),
                    conversation_id: "conv-1".into(),
                    msg_id: Some("um-2".into()),
                    r#type: "text".into(),
                    content: serde_json::json!({"content": "ordinary"}).to_string(),
                    position: Some("right".into()),
                    status: Some("finish".into()),
                    hidden: false,
                    created_at: now_ms(),
                    backend_turn_id: None,
                },
            )
            .await
            .unwrap();
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "um-1".into(),
                phase: MessageLifecyclePhase::Started,
            }))
            .unwrap();

        let row = eventually(async || {
            rows_of_type(&rig, "text")
                .await
                .into_iter()
                .find(|m| m.id == "um-1" && m.status.as_deref() == Some("finish"))
        })
        .await
        .expect("Started echo must flip the pending user row to finish");
        assert_eq!(row.status.as_deref(), Some("finish"));

        let mut saw_status_changed = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !saw_status_changed {
            match tokio::time::timeout(std::time::Duration::from_millis(200), ws.recv()).await {
                Ok(Ok(evt)) => {
                    if evt.name == "message.statusChanged" {
                        assert_eq!(evt.data["conversation_id"], "conv-1");
                        assert_eq!(evt.data["msg_id"], "um-1");
                        assert_eq!(evt.data["status"], "finish");
                        saw_status_changed = true;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_status_changed, "message.statusChanged must be broadcast");

        // An echo for an already-finish row is a no-op (guarded flip).
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "um-2".into(),
                phase: MessageLifecyclePhase::Completed,
            }))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut extra = 0;
        while let Ok(evt) = ws.try_recv() {
            if evt.name == "message.statusChanged" {
                extra += 1;
            }
        }
        assert_eq!(extra, 0, "an echo for an ordinary message must not broadcast");
    }

    /// #758 design intent: a pure background continuation (a detached exec
    /// still streaming, with NO client_msg_id association) must stay UNCLAIMED
    /// so the user keeps working — claiming it would lock the input box.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pure_background_continuation_is_not_claimed() {
        let rig = rig().await;
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "BG_DONE — the sleep finished.".into(),
            }))
            .unwrap();
        // Assert WHILE the turn is still open — a wrongly taken claim would
        // already be released again after Finish, hiding the bug.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !rig.runtime_state.is_claimed("conv-1"),
            "a pure background continuation must not be claimed"
        );
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();
        // And the turn is still delivered (persisted) as before.
        eventually(async || rows_of_type(&rig, "text").await.into_iter().next())
            .await
            .expect("background turn content must still be delivered");
    }

    /// Review fix (Task 3): a `Started` whose terminal echo was LOST (broadcast
    /// lag dropping frames, a CLI crash between phases) must not stay armed
    /// forever — a LATER background continuation is not the turn that Started
    /// announced (a serving turn's first frame follows Started within seconds)
    /// and must NOT be claimed, or the input box locks for the whole detached
    /// exec (#758's regression).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_started_without_terminal_echo_does_not_claim_a_later_turn() {
        let rig = rig_with_opts(false, std::time::Duration::from_millis(50)).await;
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "cmsg-lost".into(),
                phase: MessageLifecyclePhase::Started,
            }))
            .unwrap();
        // No Completed/Cancelled ever arrives; wait past the pending TTL.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "much later background report".into(),
            }))
            .unwrap();
        // Assert WHILE the turn is still open (a wrongly taken claim would be
        // released again after Finish, hiding the bug).
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !rig.runtime_state.is_claimed("conv-1"),
            "a stale Started must not claim a later background continuation"
        );
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();
        eventually(async || rows_of_type(&rig, "text").await.into_iter().next())
            .await
            .expect("background turn content must still be delivered");
    }

    /// A `Completed`/`Cancelled` lifecycle echo consumes the pending Started:
    /// a LATER agent-started turn with no fresh association is a pure
    /// background continuation again and must not inherit a stale claim.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_lifecycle_clears_the_pending_user_message() {
        let rig = rig().await;
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "cmsg-1".into(),
                phase: MessageLifecyclePhase::Started,
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::MessageLifecycle(MessageLifecycleData {
                client_msg_id: "cmsg-1".into(),
                phase: MessageLifecyclePhase::Completed,
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "later unrelated background report".into(),
            }))
            .unwrap();
        // Assert WHILE the turn is still open (see the test above).
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !rig.runtime_state.is_claimed("conv-1"),
            "a consumed lifecycle must not leave a stale claim behind"
        );
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();
        eventually(async || rows_of_type(&rig, "text").await.into_iter().next())
            .await
            .expect("background turn content must still be delivered");
    }

    /// While a USER turn is active, its own relay owns every frame — the watcher
    /// must not double-deliver.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frames_during_an_active_turn_are_left_to_the_turn_relay() {
        let rig = rig().await;
        let claim = rig
            .runtime_state
            .try_claim_turn("conv-1", "turn-user")
            .expect("claimed");
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "in-turn text the relay owns".into(),
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            rows_of_type(&rig, "text").await.is_empty(),
            "the watcher must stay out of an active turn"
        );
        drop(claim);
    }

    /// A title-only (ACP manager) watcher applies titles even while a user
    /// turn is ACTIVE — pi/omp fire session_info_update ~1ms before the turn's
    /// Finish, racing the per-turn relay's exit; the gate-free consumer is the
    /// only one that reliably sees it. Non-title frames must stay untouched
    /// (no orphan turns for ACP instances).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn title_only_watcher_applies_title_even_during_active_turn() {
        let rig = rig_with(true).await;
        let claim = rig
            .runtime_state
            .try_claim_turn("conv-1", "turn-user")
            .expect("claimed");
        rig.tx
            .send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({
                "title": "创建带时间戳的JSON文件"
            })))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "acp content the manager path owns".into(),
            }))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let row = rig.repo.get(&rig.user_id, "conv-1").await.unwrap().unwrap();
            if row.name == "创建带时间戳的JSON文件" {
                assert_eq!(row.name_source.as_deref(), Some("agent"));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "title-only watcher must apply mid-turn titles, name still {:?}",
                row.name
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // The stray text frame must NOT spawn an orphan turn on the ACP path.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            rows_of_type(&rig, "text").await.is_empty(),
            "title-only watcher must never deliver content frames"
        );
        drop(claim);
    }

    /// The claude generate_session_title reply lands seconds AFTER the first
    /// turn's Finish (live 2026-08-04), between turns — the watcher must apply
    /// it (guarded rename + nameUpdated broadcast), since the per-turn relay is
    /// already gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn between_turns_agent_title_renames_and_broadcasts() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({
                "title": "Fix login bug"
            })))
            .unwrap();

        // Poll until the watcher applies the rename (bounded).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let row = rig.repo.get(&rig.user_id, "conv-1").await.unwrap().unwrap();
            if row.name == "Fix login bug" {
                assert_eq!(row.name_source.as_deref(), Some("agent"));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not apply the between-turns title, name still {:?}",
                row.name
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let mut saw_name_updated = false;
        while let Ok(msg) = ws.try_recv() {
            if msg.name == "conversation.nameUpdated" {
                saw_name_updated = true;
                assert_eq!(msg.data["conversation_id"], "conv-1");
                assert_eq!(msg.data["name"], "Fix login bug");
            }
        }
        assert!(saw_name_updated, "nameUpdated must be broadcast");
    }

    /// Live 2026-08-19 (conv a7f2838a): the title reply landed 0.6s AFTER the
    /// watcher had lent its receiver to a CLI-initiated orphan turn
    /// (`run_orphan_turn`), so the watcher's own gate-free title arm never saw
    /// the frame — the nested relay was the only consumer, dropped it, and the
    /// one-shot claude latch was already completed (no retry). A title frame
    /// arriving MID-orphan-turn must still rename the conversation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn title_arriving_mid_orphan_turn_still_renames() {
        let rig = rig().await;
        // Orphan-turn content first: the watcher claims the turn and hands its
        // receiver to the nested relay before the title frame arrives.
        rig.tx
            .send(AgentStreamEvent::Text(TextEventData {
                content: "background continuation".into(),
            }))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({
                "title": "Fix login bug"
            })))
            .unwrap();
        rig.tx
            .send(AgentStreamEvent::Finish(FinishEventData::default()))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let row = rig.repo.get(&rig.user_id, "conv-1").await.unwrap().unwrap();
            if row.name == "Fix login bug" {
                assert_eq!(row.name_source.as_deref(), Some("agent"));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a title arriving mid-orphan-turn must still be applied, name still {:?}",
                row.name
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A config-options snapshot arriving BETWEEN turns must still reach the frontend.
    ///
    /// This is exactly when a mode confirmation lands for the backends that apply a
    /// switch only from the next turn (codex: "for subsequent turns", verified in
    /// samples/codex-cli/0.146.0/schema/v2/ThreadSettingsUpdateParams.json), and also
    /// when an agent changes mode on its own (claude's autonomous plan-exit emits a
    /// `system/status{permissionMode}` while idle). The per-turn relay is gone by then,
    /// so the watcher is the only path left — dropping the frame here left the picker
    /// showing a mode the agent was no longer in, with no way to notice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn between_turns_config_option_snapshot_is_forwarded() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::AcpConfigOption(serde_json::json!({
                "config_options": [{
                    "id": "mode",
                    "category": "mode",
                    "type": "select",
                    "current_value": "plan",
                    "options": [{"value": "plan"}, {"value": "default"}]
                }]
            })))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut forwarded: Option<aionui_api_types::WebSocketMessage<serde_json::Value>> = None;
        while std::time::Instant::now() < deadline && forwarded.is_none() {
            while let Ok(msg) = ws.try_recv() {
                if msg.name == "message.stream" && msg.data["type"] == "acp_config_option" {
                    forwarded = Some(msg);
                    break;
                }
            }
            if forwarded.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let msg = forwarded.expect("an out-of-turn acp_config_option must be forwarded to the frontend");
        assert_eq!(msg.data["conversation_id"], "conv-1");
        assert_eq!(
            msg.data["data"]["config_options"][0]["current_value"], "plan",
            "the confirmed value must survive the hop"
        );
    }

    /// The ACP analogue of the test above. An ACP agent reports an applied mode via
    /// `current_mode_update`, which translates to `AcpModeInfo` — and per the ACP schema
    /// the agent may change mode on its own ("Agents may also change modes autonomously
    /// and notify the client via `current_mode_update`",
    /// agent-client-protocol-schema-1.5.0/src/v1/agent.rs), i.e. with no turn in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn between_turns_acp_mode_info_is_forwarded() {
        let rig = rig().await;
        let mut ws = rig.bus.subscribe();
        rig.tx
            .send(AgentStreamEvent::AcpModeInfo(serde_json::json!({
                "current_mode_id": "plan"
            })))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut forwarded: Option<aionui_api_types::WebSocketMessage<serde_json::Value>> = None;
        while std::time::Instant::now() < deadline && forwarded.is_none() {
            while let Ok(msg) = ws.try_recv() {
                if msg.name == "message.stream" && msg.data["type"] == "acp_mode_info" {
                    forwarded = Some(msg);
                    break;
                }
            }
            if forwarded.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let msg = forwarded.expect("an out-of-turn acp_mode_info must be forwarded to the frontend");
        assert_eq!(msg.data["data"]["current_mode_id"], "plan");
    }

    /// Ticket 05 + L2 R1 Spec Advisory #1 guard: `BackgroundStreamWatcher` wires
    /// `subscribe_with_sequenced_lag_probe()` onto orphan-turn `StreamRelay`s AND
    /// tracks `consumed_terminal_seq` so a mid-orphan-turn lag never replays an
    /// earlier turn's `Finish`, while an orphan turn whose own `Finish` falls off
    /// the broadcast ring converges immediately (`turn.completed`) without waiting
    /// 180s for `ORPHAN_TURN_IDLE_MS` (synchronized deterministically without sleeps).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orphan_turn_recovers_dropped_finish_via_lag_probe_without_replaying_prior_turn() {
        let db = init_database_memory().await.unwrap();
        let user_repo = SqliteUserRepository::new(db.pool().clone());
        let user = user_repo.create_user("user-lag-orphan", "hash").await.unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        repo.create(&ConversationRow {
            id: "conv-lag-orphan".into(),
            user_id: user.id.clone(),
            name: "test".into(),
            r#type: "claude".into(),
            extra: "{}".into(),
            model: None,
            status: Some("running".into()),
            source: Some("aionui".into()),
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

        let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(256));
        let runtime_state = Arc::new(ConversationRuntimeStateService::default());

        let (tx, rx) = broadcast::channel::<AgentStreamEvent>(8);
        let last_terminal: Arc<std::sync::Mutex<Option<(u64, AgentStreamEvent)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let consumed_terminal_seq = Arc::new(AtomicU64::new(0));

        let seq_probe: SequencedLagTerminalProbe = {
            let last_terminal = Arc::clone(&last_terminal);
            Arc::new(move |min_exclusive_seq| {
                last_terminal
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(seq, ev)| (*seq > min_exclusive_seq).then(|| (*seq, ev.clone())))
            })
        };

        let watcher = BackgroundStreamWatcher {
            conversation_id: "conv-lag-orphan".into(),
            user_id: user.id.clone(),
            repo: repo.clone(),
            broadcaster: bus.clone(),
            persistence: RuntimePersistenceCoordinator::new(Arc::clone(&runtime_state)),
            runtime_state: Arc::clone(&runtime_state),
            title_only: false,
            pending_started_ttl: PENDING_STARTED_TTL,
            consumed_terminal_seq: Arc::clone(&consumed_terminal_seq),
            sequenced_lag_probe: Some(seq_probe),
            compaction_hooks: Arc::new(std::sync::RwLock::new(Vec::new())),
        };
        let watcher_handle = tokio::spawn(watcher.run(rx));
        let mut ws = bus.subscribe();

        // 1. User Turn 1 completes while turn claim is active -> `last_terminal = (1, Finish)`.
        //    Deterministically wait for `consumed_terminal_seq == 1` before releasing `user_claim`.
        let user_claim = runtime_state.claim_for_agent_turn("conv-lag-orphan", "user-turn-1");
        let turn1_finish = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-1".into()),
            ..Default::default()
        });
        *last_terminal.lock().unwrap() = Some((1, turn1_finish.clone()));
        tx.send(turn1_finish).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while consumed_terminal_seq.load(Ordering::SeqCst) < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher must consume User Turn 1 Finish while claim is active");
        drop(user_claim);

        // 2. CLI-initiated orphan turn begins: wait deterministically on `ws` for the opening
        //    `message.stream` frame, then overflow the 8-slot source channel mid-flight BEFORE Finish.
        tx.send(AgentStreamEvent::Text(TextEventData {
            content: "ORPHAN_START ".into(),
        }))
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt)
                        if evt.name == "message.stream"
                            && evt.data.pointer("/data/content").and_then(|v| v.as_str()) == Some("ORPHAN_START ") =>
                    {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("ws closed before ORPHAN_START"),
                }
            }
        })
        .await
        .expect("orphan turn must broadcast ORPHAN_START");

        // Overflow the 8-slot source channel with non-terminal frames while orphan turn is open,
        // followed by a post-lag sentinel delta proving the orphan relay stayed open (did NOT
        // replay User Turn 1's Finish).
        for idx in 0..16 {
            let _ = tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "seq": idx })));
        }
        tx.send(AgentStreamEvent::Text(TextEventData {
            content: "STILL_OPEN".into(),
        }))
        .unwrap();
        let mut premature_completed = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => {
                        premature_completed = true;
                        break;
                    }
                    Ok(evt)
                        if evt.name == "message.stream"
                            && evt
                                .data
                                .pointer("/data/content")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| s.contains("STILL_OPEN")) =>
                    {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("ws closed before STILL_OPEN"),
                }
            }
        })
        .await
        .expect("orphan turn must stay open and deliver post-lag STILL_OPEN text");
        assert!(
            !premature_completed,
            "mid-orphan-turn lag must NOT replay User Turn 1's Finish"
        );

        // 3. Orphan turn emits Finish AND overflows the 8-slot source channel before drain ->
        //    sequenced_lag_probe recovers Finish immediately without waiting 180s for idle timeout!
        let orphan_finish = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-1".into()),
            ..Default::default()
        });
        *last_terminal.lock().unwrap() = Some((2, orphan_finish.clone()));
        let _ = tx.send(orphan_finish);
        for idx in 16..32 {
            let _ = tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "seq": idx })));
        }

        let saw_completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => return true,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            saw_completed,
            "orphan turn must recover dropped Finish via sequenced_lag_probe and emit turn.completed"
        );
        assert_eq!(consumed_terminal_seq.load(Ordering::SeqCst), 2);

        drop(tx);
        let _ = watcher_handle.await;
    }

    /// L2 R1 Spec #4 regression test: when `Finish(A) -> Text(B) -> Finish(B)` are already
    /// pre-queued in `rx` (so producer `last_terminal` is ALREADY `(2, Finish(B))` before
    /// the watcher polls `Finish(A)`), consuming `Finish(A)` increments `consumed_terminal_seq`
    /// by 1 (`0 -> 1`, NEVER jumping to producer head `2`). When `run_orphan_turn` enters on
    /// `Text(B)` and a subsequent burst evicts `Finish(B)` from `rx`, `sequenced_lag_probe(1)`
    /// recovers `(2, Finish(B))` immediately instead of stalling 180s!
    #[tokio::test]
    async fn orphan_turn_prequeued_multi_turn_recovers_second_finish_via_sequenced_lag_probe() {
        let db = init_database_memory().await.unwrap();
        let user_repo = SqliteUserRepository::new(db.pool().clone());
        let user = user_repo.create_user("user-spec4", "hash").await.unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        repo.create(&ConversationRow {
            id: "conv-spec4".into(),
            user_id: user.id.clone(),
            name: "test".into(),
            r#type: "claude".into(),
            extra: "{}".into(),
            model: None,
            status: Some("running".into()),
            source: Some("aionui".into()),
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

        let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(256));
        let runtime_state = Arc::new(ConversationRuntimeStateService::default());

        // 256-slot channel: pre-queue `Finish(A)`, `Text(B)`, 180 non-terminal frames (exceeding
        // Tokio's 128-poll coop budget so `run_orphan_turn` deterministically yields inside `B`
        // before reaching `Finish(B)`), and `Finish(B)` BEFORE spawning the watcher.
        let (tx, rx) = broadcast::channel::<AgentStreamEvent>(256);
        let finish_a = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-a".into()),
            runtime_terminal_seq: 1,
            ..Default::default()
        });
        let finish_b = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-b".into()),
            runtime_terminal_seq: 2,
            ..Default::default()
        });
        tx.send(finish_a).unwrap();
        tx.send(AgentStreamEvent::Text(TextEventData {
            content: "ORPHAN_B_BODY".into(),
        }))
        .unwrap();
        for idx in 0..180 {
            tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "pre": idx })))
                .unwrap();
        }
        tx.send(finish_b.clone()).unwrap();

        // Producer head is ALREADY at seq=2 (`Finish(B)`) before watcher polls `Finish(A)`.
        let last_terminal: Arc<std::sync::Mutex<Option<(u64, AgentStreamEvent)>>> =
            Arc::new(std::sync::Mutex::new(Some((2, finish_b))));
        let consumed_terminal_seq = Arc::new(AtomicU64::new(0));
        let seq_probe: SequencedLagTerminalProbe = {
            let last_terminal = Arc::clone(&last_terminal);
            Arc::new(move |min_exclusive_seq| {
                last_terminal
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(seq, ev)| (*seq > min_exclusive_seq).then(|| (*seq, ev.clone())))
            })
        };

        let mut ws = bus.subscribe();
        let watcher = BackgroundStreamWatcher {
            conversation_id: "conv-spec4".into(),
            user_id: user.id.clone(),
            repo: repo.clone(),
            broadcaster: bus.clone(),
            persistence: RuntimePersistenceCoordinator::new(Arc::clone(&runtime_state)),
            runtime_state: Arc::clone(&runtime_state),
            title_only: false,
            pending_started_ttl: PENDING_STARTED_TTL,
            consumed_terminal_seq: Arc::clone(&consumed_terminal_seq),
            sequenced_lag_probe: Some(seq_probe),
            compaction_hooks: Arc::new(std::sync::RwLock::new(Vec::new())),
        };
        let watcher_handle = tokio::spawn(watcher.run(rx));

        // Yield once so watcher consumes `Finish(A)` (`consumed_terminal_seq`: 0 -> 1), enters
        // `run_orphan_turn` on `Text(B)`, and yields at Tokio's coop boundary BEFORE `Finish(B)`.
        while consumed_terminal_seq.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            consumed_terminal_seq.load(Ordering::SeqCst),
            1,
            "watcher must increment consumed_terminal_seq by 1 on Finish(A), not jump to producer head 2"
        );

        // Overflow the 256-slot channel to evict the queued `Finish(B)` while `run_orphan_turn` is open.
        for idx in 0..300 {
            let _ = tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "burst": idx })));
        }

        let saw_completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => return true,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            saw_completed,
            "Spec #4: Finish(B) evicted after pre-queued Finish(A) must be recovered via sequenced_lag_probe"
        );
        assert_eq!(consumed_terminal_seq.load(Ordering::SeqCst), 2);

        drop(tx);
        let _ = watcher_handle.await;
    }

    /// L2 R2 Patch Regression #2: If `Finish(A, seq=1)` is lost on an outer `RecvError::Lagged`
    /// and the watcher subsequently consumes `Finish(B, runtime_terminal_seq=2)`, `note_upstream_terminal`
    /// advances `consumed_terminal_seq` via `fetch_max(2)` to `2` (never `1`). When Orphan Turn C
    /// later lags mid-flight before C's own terminal, `sequenced_lag_probe(2)` returns `None` and
    /// NEVER replays `Finish(B, seq=2)` into C!
    #[tokio::test]
    async fn orphan_turn_after_lagged_gap_and_consumed_b_does_not_replay_b_on_c_lag() {
        let db = init_database_memory().await.unwrap();
        let user_repo = SqliteUserRepository::new(db.pool().clone());
        let user = user_repo.create_user("user-r2-reg2", "hash").await.unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        repo.create(&ConversationRow {
            id: "conv-r2-reg2".into(),
            user_id: user.id.clone(),
            name: "test".into(),
            r#type: "claude".into(),
            extra: "{}".into(),
            model: None,
            status: Some("running".into()),
            source: Some("aionui".into()),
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

        let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(256));
        let runtime_state = Arc::new(ConversationRuntimeStateService::default());
        let (tx, rx) = broadcast::channel::<AgentStreamEvent>(8);

        let finish_a = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-a".into()),
            runtime_terminal_seq: 1,
            ..Default::default()
        });
        let finish_b = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-b".into()),
            runtime_terminal_seq: 2,
            ..Default::default()
        });
        let last_terminal: Arc<std::sync::Mutex<Option<(u64, AgentStreamEvent)>>> =
            Arc::new(std::sync::Mutex::new(Some((1, finish_a.clone()))));
        let consumed_terminal_seq = Arc::new(AtomicU64::new(0));
        let seq_probe: SequencedLagTerminalProbe = {
            let last_terminal = Arc::clone(&last_terminal);
            Arc::new(move |min_exclusive_seq| {
                last_terminal
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(seq, ev)| (*seq > min_exclusive_seq).then(|| (*seq, ev.clone())))
            })
        };

        // 1. Overflow the 8-slot channel BEFORE spawning the watcher so `Finish(A, seq=1)` is
        //    evicted via `RecvError::Lagged` and `consumed_terminal_seq` remains `0`.
        tx.send(finish_a).unwrap();
        for idx in 0..12 {
            let _ = tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "gap": idx })));
        }

        let mut ws = bus.subscribe();
        let watcher = BackgroundStreamWatcher {
            conversation_id: "conv-r2-reg2".into(),
            user_id: user.id.clone(),
            repo: repo.clone(),
            broadcaster: bus.clone(),
            persistence: RuntimePersistenceCoordinator::new(Arc::clone(&runtime_state)),
            runtime_state: Arc::clone(&runtime_state),
            title_only: false,
            pending_started_ttl: PENDING_STARTED_TTL,
            consumed_terminal_seq: Arc::clone(&consumed_terminal_seq),
            sequenced_lag_probe: Some(seq_probe),
            compaction_hooks: Arc::new(std::sync::RwLock::new(Vec::new())),
        };
        let watcher_handle = tokio::spawn(watcher.run(rx));

        // 2. Emit `Finish(B, runtime_terminal_seq=2)`: watcher consumes it and MUST advance
        //    `consumed_terminal_seq` from `0` straight to `2` (not `1`)!
        *last_terminal.lock().unwrap() = Some((2, finish_b.clone()));
        tx.send(finish_b).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while consumed_terminal_seq.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher must consume Finish(B)");
        assert_eq!(
            consumed_terminal_seq.load(Ordering::SeqCst),
            2,
            "Regression #2: consuming Finish(B, seq=2) after missing A(seq=1) must advance watermark to 2"
        );

        // 3. Start Orphan Turn C, overflow the 8-slot `rx` mid-flight BEFORE C finishes, and verify
        //    `Finish(B, seq=2)` is NOT replayed to close C prematurely!
        tx.send(AgentStreamEvent::Text(TextEventData {
            content: "ORPHAN_C_START ".into(),
        }))
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt)
                        if evt.name == "message.stream"
                            && evt.data.pointer("/data/content").and_then(|v| v.as_str())
                                == Some("ORPHAN_C_START ") =>
                    {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("ws closed before ORPHAN_C_START"),
                }
            }
        })
        .await
        .expect("Orphan Turn C must broadcast ORPHAN_C_START");

        for idx in 0..16 {
            let _ = tx.send(AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "c_lag": idx })));
        }
        tx.send(AgentStreamEvent::Text(TextEventData {
            content: "ORPHAN_C_STILL_OPEN".into(),
        }))
        .unwrap();

        let mut premature_completed = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => {
                        premature_completed = true;
                        break;
                    }
                    Ok(evt)
                        if evt.name == "message.stream"
                            && evt
                                .data
                                .pointer("/data/content")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| s.contains("ORPHAN_C_STILL_OPEN")) =>
                    {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("ws closed before ORPHAN_C_STILL_OPEN"),
                }
            }
        })
        .await
        .expect("Orphan Turn C must stay open across mid-turn lag");
        assert!(
            !premature_completed,
            "Regression #2: Orphan Turn C must NOT replay already-consumed Finish(B, seq=2)"
        );

        // 4. Emit `Finish(C, runtime_terminal_seq=3)` and verify clean completion.
        let finish_c = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-c".into()),
            runtime_terminal_seq: 3,
            ..Default::default()
        });
        *last_terminal.lock().unwrap() = Some((3, finish_c.clone()));
        tx.send(finish_c).unwrap();
        let saw_c_completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => return true,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(saw_c_completed, "Orphan Turn C must settle on Finish(C, seq=3)");
        assert_eq!(consumed_terminal_seq.load(Ordering::SeqCst), 3);

        drop(tx);
        let _ = watcher_handle.await;
    }

    /// L2 R2 Patch Regression #3: When `run_orphan_turn` reads `Finish` or `Error` from upstream
    /// `rx` (advancing `consumed_terminal_seq`) while downstream `StreamRelay` is paused in DB
    /// persistence, and >4,096 subsequent frames overflow internal `feed_tx`/`feed_rx` evicting
    /// that terminal without upstream `rx` lagging, `StreamRelay`'s dedicated `relay_floor`
    /// recovers both `Finish` (on open channel) and `Error` (even if source channel closes)!
    #[tokio::test]
    async fn orphan_turn_recovers_terminal_evicted_from_internal_feed_rx_overflow() {
        use aionui_ai_agent::protocol::events::ErrorEventData;

        struct GatedToolCallRepo {
            inner: Arc<SqliteConversationRepository>,
            gate_armed: std::sync::atomic::AtomicBool,
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl IConversationRepository for GatedToolCallRepo {
            async fn get(&self, user_id: &str, id: &str) -> Result<Option<ConversationRow>, aionui_db::DbError> {
                self.inner.get(user_id, id).await
            }
            async fn owner_user_id(&self, id: &str) -> Result<Option<String>, aionui_db::DbError> {
                self.inner.owner_user_id(id).await
            }
            async fn create(&self, row: &ConversationRow) -> Result<(), aionui_db::DbError> {
                self.inner.create(row).await
            }
            async fn update(
                &self,
                user_id: &str,
                id: &str,
                updates: &aionui_db::ConversationRowUpdate,
            ) -> Result<(), aionui_db::DbError> {
                self.inner.update(user_id, id, updates).await
            }
            async fn delete(&self, user_id: &str, id: &str) -> Result<(), aionui_db::DbError> {
                self.inner.delete(user_id, id).await
            }
            async fn list_paginated(
                &self,
                user_id: &str,
                filters: &aionui_db::ConversationFilters,
            ) -> Result<aionui_common::PaginatedResult<ConversationRow>, aionui_db::DbError> {
                self.inner.list_paginated(user_id, filters).await
            }
            async fn find_by_source_and_chat(
                &self,
                user_id: &str,
                source: &str,
                chat_id: &str,
                agent_type: &str,
            ) -> Result<Option<ConversationRow>, aionui_db::DbError> {
                self.inner
                    .find_by_source_and_chat(user_id, source, chat_id, agent_type)
                    .await
            }
            async fn list_by_cron_job(
                &self,
                user_id: &str,
                cron_job_id: &str,
            ) -> Result<Vec<ConversationRow>, aionui_db::DbError> {
                self.inner.list_by_cron_job(user_id, cron_job_id).await
            }
            async fn list_associated(
                &self,
                user_id: &str,
                conversation_id: &str,
            ) -> Result<Vec<ConversationRow>, aionui_db::DbError> {
                self.inner.list_associated(user_id, conversation_id).await
            }
            async fn list_visible_text_messages_batch(
                &self,
                user_id: &str,
                conv_id: &str,
                after: Option<&aionui_db::MessagePageCursor>,
            ) -> Result<Vec<aionui_db::TextMessageTurnRow>, aionui_db::DbError> {
                self.inner
                    .list_visible_text_messages_batch(user_id, conv_id, after)
                    .await
            }

            async fn list_messages_page(
                &self,
                user_id: &str,
                conv_id: &str,
                params: &aionui_db::MessagePageParams,
            ) -> Result<aionui_db::MessagePageResult, aionui_db::DbError> {
                self.inner.list_messages_page(user_id, conv_id, params).await
            }
            async fn insert_message(
                &self,
                user_id: &str,
                message: &aionui_db::models::MessageRow,
            ) -> Result<(), aionui_db::DbError> {
                if message.r#type == "tool_call" && self.gate_armed.swap(false, Ordering::SeqCst) {
                    self.entered.notify_waiters();
                    self.release.notified().await;
                }
                self.inner.insert_message(user_id, message).await
            }
            async fn update_message(
                &self,
                user_id: &str,
                conversation_id: &str,
                id: &str,
                updates: &aionui_db::MessageRowUpdate,
            ) -> Result<(), aionui_db::DbError> {
                self.inner.update_message(user_id, conversation_id, id, updates).await
            }
            async fn delete_messages_by_conversation(
                &self,
                user_id: &str,
                conv_id: &str,
            ) -> Result<(), aionui_db::DbError> {
                self.inner.delete_messages_by_conversation(user_id, conv_id).await
            }
            async fn get_message_by_msg_id(
                &self,
                user_id: &str,
                conv_id: &str,
                msg_id: &str,
                msg_type: &str,
            ) -> Result<Option<aionui_db::models::MessageRow>, aionui_db::DbError> {
                self.inner
                    .get_message_by_msg_id(user_id, conv_id, msg_id, msg_type)
                    .await
            }
            async fn search_messages(
                &self,
                user_id: &str,
                keyword: &str,
                page: u32,
                page_size: u32,
            ) -> Result<aionui_common::PaginatedResult<aionui_db::MessageSearchRow>, aionui_db::DbError> {
                self.inner.search_messages(user_id, keyword, page, page_size).await
            }
        }

        let db = init_database_memory().await.unwrap();
        let user_repo = SqliteUserRepository::new(db.pool().clone());
        let user = user_repo.create_user("user-r2-reg3", "hash").await.unwrap();
        let sqlite_repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        sqlite_repo
            .create(&ConversationRow {
                id: "conv-r2-reg3".into(),
                user_id: user.id.clone(),
                name: "test".into(),
                r#type: "claude".into(),
                extra: "{}".into(),
                model: None,
                status: Some("running".into()),
                source: Some("aionui".into()),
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

        let gated_repo = Arc::new(GatedToolCallRepo {
            inner: Arc::clone(&sqlite_repo),
            gate_armed: std::sync::atomic::AtomicBool::new(true),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let bus = Arc::new(aionui_realtime::BroadcastEventBus::new(8_192));
        let runtime_state = Arc::new(ConversationRuntimeStateService::default());
        // 8,192-slot upstream `tx` so upstream `rx` NEVER lags while internal 4,096-slot `feed_rx` overflows!
        let (tx, rx) = broadcast::channel::<AgentStreamEvent>(8_192);
        let last_terminal: Arc<std::sync::Mutex<Option<(u64, AgentStreamEvent)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let consumed_terminal_seq = Arc::new(AtomicU64::new(1));
        let seq_probe: SequencedLagTerminalProbe = {
            let last_terminal = Arc::clone(&last_terminal);
            Arc::new(move |min_exclusive_seq| {
                last_terminal
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|(seq, ev)| (*seq > min_exclusive_seq).then(|| (*seq, ev.clone())))
            })
        };

        let mut ws = bus.subscribe();
        let repo_dyn: Arc<dyn IConversationRepository> = gated_repo.clone();
        let watcher = BackgroundStreamWatcher {
            conversation_id: "conv-r2-reg3".into(),
            user_id: user.id.clone(),
            repo: repo_dyn,
            broadcaster: bus.clone(),
            persistence: RuntimePersistenceCoordinator::new(Arc::clone(&runtime_state)),
            runtime_state: Arc::clone(&runtime_state),
            title_only: false,
            pending_started_ttl: PENDING_STARTED_TTL,
            consumed_terminal_seq: Arc::clone(&consumed_terminal_seq),
            sequenced_lag_probe: Some(seq_probe),
            compaction_hooks: Arc::new(std::sync::RwLock::new(Vec::new())),
        };
        let watcher_handle = tokio::spawn(watcher.run(rx));

        // Part A: Pause Orphan Turn B inside `persist_tool_call`, feed `Finish(B, seq=2)` + 4,200
        // frames so `run_orphan_turn` advances `consumed_terminal_seq = 2` and evicts `Finish(B)`
        // from internal `feed_rx`, then release persistence and verify fast `turn.completed`!
        let entered_b = gated_repo.entered.notified();
        tokio::pin!(entered_b);
        entered_b.as_mut().enable();
        tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "call-b".into(),
            name: "Bash".into(),
            args: serde_json::json!({ "command": "echo b" }),
            status: ToolCallStatus::Running,
            input: None,
            output: None,
            description: None,
            parent_call_id: None,
        }))
        .unwrap();
        entered_b.await;

        let finish_b = AgentStreamEvent::Finish(FinishEventData {
            session_id: Some("sid-b".into()),
            runtime_terminal_seq: 2,
            ..Default::default()
        });
        *last_terminal.lock().unwrap() = Some((2, finish_b.clone()));
        tx.send(finish_b).unwrap();
        for idx in 0..4_200 {
            tx.send(AgentStreamEvent::AcpSessionInfo(
                serde_json::json!({ "overflow_b": idx }),
            ))
            .unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while consumed_terminal_seq.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run_orphan_turn must consume Finish(B) from upstream rx before feed_rx unpauses");

        gated_repo.release.notify_waiters();
        let saw_b_completed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ws.recv().await {
                    Ok(evt) if evt.name == "turn.completed" => return true,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            saw_b_completed,
            "Regression #3: StreamRelay must recover Finish(B, seq=2) evicted from internal feed_rx via separate relay_floor"
        );

        // Part B: Same internal `feed_rx` >4,096 eviction on `Error(C, seq=3)` followed by source
        // channel close (`drop(tx)`) -> must recover `Error(C)` and persist the error tip!
        gated_repo.gate_armed.store(true, Ordering::SeqCst);
        let entered_c = gated_repo.entered.notified();
        tokio::pin!(entered_c);
        entered_c.as_mut().enable();
        tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "call-c".into(),
            name: "Bash".into(),
            args: serde_json::json!({ "command": "echo c" }),
            status: ToolCallStatus::Running,
            input: None,
            output: None,
            description: None,
            parent_call_id: None,
        }))
        .unwrap();
        entered_c.await;

        let mut err_data = ErrorEventData::legacy("orphan worker fatal crash", None);
        err_data.runtime_terminal_seq = 3;
        let error_c = AgentStreamEvent::Error(err_data);
        *last_terminal.lock().unwrap() = Some((3, error_c.clone()));
        tx.send(error_c).unwrap();
        for idx in 0..4_200 {
            tx.send(AgentStreamEvent::AcpSessionInfo(
                serde_json::json!({ "overflow_c": idx }),
            ))
            .unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while consumed_terminal_seq.load(Ordering::SeqCst) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("run_orphan_turn must consume Error(C) from upstream rx");
        drop(tx);
        gated_repo.release.notify_waiters();

        tokio::time::timeout(std::time::Duration::from_secs(2), watcher_handle)
            .await
            .expect("watcher must exit promptly after Error(C) recovery")
            .expect("watcher join");

        let page = sqlite_repo
            .list_messages_page(
                &user.id,
                "conv-r2-reg3",
                &aionui_db::MessagePageParams {
                    limit: 50,
                    direction: aionui_db::MessagePageDirection::InitialLatest,
                },
            )
            .await
            .unwrap();
        assert!(
            page.items
                .iter()
                .any(|m| m.r#type == "tips" && m.content.contains("orphan worker fatal crash")),
            "Regression #3: evicted Error(C, seq=3) on closed feed_rx must still be recovered and persisted"
        );
    }
}
