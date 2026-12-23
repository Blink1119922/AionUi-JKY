use std::{collections::HashMap, sync::Arc};

use aionui_ai_agent::protocol::events::{
    ErrorEventData, TipType, TipsEventData,
    tool_call::{AcpToolCallStatus, ToolCallStatus, ToolGroupEntry, ToolGroupStatus},
};
use aionui_api_types::{ConversationRuntimeSummary, WebSocketMessage};
use aionui_common::{ErrorChain, normalize_keys_to_snake_case, now_ms};
use aionui_db::models::MessageRow;
use aionui_db::{ConversationRowUpdate, DbError, IConversationRepository, MessageRowUpdate};
use aionui_realtime::EventBroadcaster;
use serde_json::json;
use tracing::{debug, error, warn};

use crate::runtime_completion::RuntimeCompletionPublisher;
use crate::runtime_persistence::{RuntimePersistenceCoordinator, RuntimeWriteKind};
use crate::service::ConversationService;

fn is_not_found(err: &DbError) -> bool {
    matches!(err, DbError::NotFound(_))
}

fn is_foreign_key_constraint(err: &DbError) -> bool {
    err.to_string().contains("FOREIGN KEY constraint failed")
}

fn is_deleted_during_stream_persistence(err: &DbError) -> bool {
    is_not_found(err) || is_foreign_key_constraint(err)
}

fn log_persist_error(err: &DbError, message: &'static str) {
    if is_deleted_during_stream_persistence(err) {
        debug!(error = %ErrorChain(err), "{message}; conversation was likely deleted during stream finalization");
    } else {
        error!(error = %ErrorChain(err), "{message}");
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TextSegmentState {
    pub id: String,
    pub buffer: String,
    pub created_at: i64,
    pub record_created: bool,
    pub flush_counter: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedTextSegment {
    pub id: String,
    pub started_at: i64,
    pub completed_at: i64,
}

impl PersistedTextSegment {
    pub fn content(&self, text: &str) -> serde_json::Value {
        json!({ "content": text, "started_at": self.started_at, "completed_at": self.completed_at })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ThinkingSegmentState {
    pub id: String,
    pub buffer: String,
    pub started_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinalTextOverride {
    pub segment: PersistedTextSegment,
    pub text: String,
    pub hidden: bool,
}

#[derive(Default)]
pub(crate) struct FinalTextWrite<'a> {
    pub overrides: Vec<FinalTextOverride>,
    // Overrides are broadcast even on DB errors. Only a confirmed write
    // can identify the final visible row for a later exact read.
    pub visible_id: Option<&'a str>,
}

/// Only the server's own first observation or a persisted timestamp is authoritative.
/// Keep the terminal status as well so a late delta can enrich a card without
/// putting it back into the running state on the live stream.
#[derive(Clone)]
struct CallTime<S> {
    // Legacy records can have a physical primary key distinct from the call ID.
    row_id: Option<String>,
    start: i64,
    end: Option<i64>,
    terminal: Option<S>,
}

impl<S: Copy> CallTime<S> {
    fn new(start: i64) -> Self {
        Self {
            row_id: None,
            start,
            end: None,
            terminal: None,
        }
    }

    fn stamp(&mut self, now: i64, terminal: bool, status: &mut S, start: &mut Option<i64>, end: &mut Option<i64>) {
        if let Some(frozen) = self.terminal {
            // A legacy terminal row has no end time. A replay cannot date it.
            *status = frozen;
        } else if terminal {
            self.end.get_or_insert(now.max(self.start));
            self.terminal = Some(*status);
        }
        *start = Some(self.start);
        *end = self.end;
    }
}

impl<S: serde::de::DeserializeOwned> CallTime<S> {
    fn from_row(row: &MessageRow, path: &str, now: i64) -> Self {
        let value: serde_json::Value = serde_json::from_str(&row.content).unwrap_or_default();
        let body = value.pointer(path).unwrap_or(&serde_json::Value::Null);
        let start = body["started_at"]
            .as_i64()
            .filter(|n| *n > 0)
            .unwrap_or(if row.created_at > 0 { row.created_at } else { now });
        let end = body["completed_at"].as_i64().filter(|n| *n >= start);
        let terminal = if matches!(row.status.as_deref(), Some("finish" | "error")) {
            serde_json::from_value(body["status"].clone()).ok()
        } else {
            None
        };
        Self {
            row_id: Some(row.id.clone()),
            start,
            end,
            terminal,
        }
    }
}

#[derive(Clone)]
pub(crate) struct StreamPersistenceAdapter {
    user_id: String,
    conversation_id: String,
    msg_id: String,
    repo: Arc<dyn IConversationRepository>,
    persistence: Option<RuntimePersistenceCoordinator>,
    group_calls: HashMap<String, CallTime<ToolGroupStatus>>,
    calls: HashMap<String, CallTime<ToolCallStatus>>,
    acp_calls: HashMap<String, CallTime<Option<AcpToolCallStatus>>>,
    /// The backend's own id for the in-flight turn (codex `Turn.id`), stamped
    /// onto every message row this adapter persists — the lookup key for
    /// `thread/fork`'s `lastTurnId`. Set by the relay on the internal
    /// `BackendTurnBound` frame; `None` for backends without one (claude/ACP).
    /// Shared across clones (the relay and its helpers clone the adapter).
    backend_turn_id: Arc<std::sync::Mutex<Option<String>>>,
}

pub(crate) fn frame_created_at(kind: &str, data: &serde_json::Value) -> i64 {
    let body = match kind {
        "acp_tool_call" => &data["update"],
        "tool_group" => &data[0],
        _ => data,
    };
    body["started_at"].as_i64().filter(|n| *n > 0).unwrap_or_else(now_ms)
}

impl StreamPersistenceAdapter {
    pub fn new(
        user_id: String,
        conversation_id: String,
        msg_id: String,
        repo: Arc<dyn IConversationRepository>,
        persistence: Option<RuntimePersistenceCoordinator>,
    ) -> Self {
        Self {
            user_id,
            conversation_id,
            msg_id,
            repo,
            persistence,
            group_calls: HashMap::new(),
            calls: HashMap::new(),
            acp_calls: HashMap::new(),
            backend_turn_id: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Record the backend's turn id for the in-flight turn (relay-only).
    pub(crate) fn set_backend_turn_id(&self, backend_turn_id: String) {
        *self.backend_turn_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(backend_turn_id);
    }

    /// The stamp every persisted message row of the current turn carries.
    /// Also read by the relay so live `message.stream` frames carry the anchor
    /// (without it, mid-history fork entries only appear after a reload).
    pub(crate) fn current_backend_turn_id(&self) -> Option<String> {
        self.backend_turn_id.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn with_persistence(mut self, persistence: RuntimePersistenceCoordinator) -> Self {
        self.persistence = Some(persistence);
        self
    }

    #[tracing::instrument(skip_all, fields(conversation_id = %self.conversation_id))]
    pub async fn complete_conversation(
        &self,
        broadcaster: &Arc<dyn EventBroadcaster>,
        turn_id: &str,
        runtime: Option<ConversationRuntimeSummary>,
    ) {
        if let Some(persistence) = &self.persistence {
            RuntimeCompletionPublisher::new(
                self.user_id.clone(),
                self.repo.clone(),
                broadcaster.clone(),
                persistence.clone(),
            )
            .publish(&self.conversation_id, turn_id, runtime)
            .await;
            return;
        }

        let update = ConversationRowUpdate {
            status: Some("finished".to_owned()),
            updated_at: Some(now_ms()),
            ..Default::default()
        };
        if let Err(e) = self.repo.update(&self.user_id, &self.conversation_id, &update).await {
            log_persist_error(&e, "Failed to update conversation status");
        }

        let payload = json!({
            "user_id": self.user_id,
            "conversation_id": self.conversation_id,
            "session_id": self.conversation_id,
            "turn_id": turn_id,
            "status": "finished",
            "canSendMessage": true,
            "runtime": runtime,
        });
        broadcaster.broadcast(WebSocketMessage::new("turn.completed", payload));

        debug!(conversation_id = %self.conversation_id, turn_id, status = "finished", "Turn completed");
    }

    fn allows_write(&self, kind: RuntimeWriteKind) -> bool {
        self.persistence
            .as_ref()
            .is_none_or(|persistence| persistence.allows(&self.conversation_id, kind))
    }

    #[tracing::instrument(skip_all)]
    pub async fn flush_text_segment(&self, segment: &mut TextSegmentState) {
        if !self.allows_write(RuntimeWriteKind::AssistantTextFlush) {
            return;
        }
        if segment.buffer.is_empty() {
            return;
        }

        let content = json!({ "content": segment.buffer, "started_at": segment.created_at }).to_string();

        if segment.record_created {
            let update = MessageRowUpdate {
                content: Some(content),
                status: Some(Some("work".into())),
                hidden: None,
            };
            if let Err(e) = self
                .repo
                .update_message(&self.user_id, &self.conversation_id, &segment.id, &update)
                .await
            {
                log_persist_error(&e, "Failed to update streaming text segment");
            }
        } else {
            let row = MessageRow {
                id: segment.id.clone(),
                conversation_id: self.conversation_id.clone(),
                msg_id: Some(segment.id.clone()),
                r#type: "text".into(),
                content,
                position: Some("left".into()),
                status: Some("work".into()),
                hidden: false,
                created_at: segment.created_at,
                backend_turn_id: self.current_backend_turn_id(),
            };
            match self.repo.insert_message(&self.user_id, &row).await {
                Ok(()) => segment.record_created = true,
                Err(e) => log_persist_error(&e, "Failed to create streaming text segment"),
            }
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn finalize_text_segment(
        &self,
        segment: &TextSegmentState,
        status: &str,
    ) -> Option<PersistedTextSegment> {
        if !self.allows_write(RuntimeWriteKind::AssistantTextFinalize) {
            return None;
        }
        if segment.buffer.is_empty() {
            return None;
        }

        let closed = PersistedTextSegment {
            id: segment.id.clone(),
            started_at: segment.created_at,
            completed_at: now_ms().max(segment.created_at),
        };
        let content = closed.content(&segment.buffer).to_string();
        if segment.record_created {
            let update = MessageRowUpdate {
                content: Some(content),
                status: Some(Some(status.to_owned())),
                hidden: Some(false),
            };
            if let Err(e) = self
                .repo
                .update_message(&self.user_id, &self.conversation_id, &segment.id, &update)
                .await
            {
                log_persist_error(&e, "Failed to finalize text segment");
                return None;
            }
        } else {
            let row = MessageRow {
                id: segment.id.clone(),
                conversation_id: self.conversation_id.clone(),
                msg_id: Some(segment.id.clone()),
                r#type: "text".into(),
                content,
                position: Some("left".into()),
                status: Some(status.to_owned()),
                hidden: false,
                created_at: segment.created_at,
                backend_turn_id: self.current_backend_turn_id(),
            };
            if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
                log_persist_error(&e, "Failed to create finalized text segment");
                return None;
            }
        }

        Some(closed)
    }

    #[tracing::instrument(skip_all)]
    pub async fn persist_final_text<'a>(
        &self,
        text_segments: &'a [PersistedTextSegment],
        status: &str,
        final_text: &str,
        hidden: bool,
        rewrite_segments: bool,
    ) -> FinalTextWrite<'a> {
        let mut write = FinalTextWrite::default();
        if !self.allows_write(RuntimeWriteKind::TerminalFinalize) {
            return write;
        }

        if let Some(primary_segment) = text_segments.first() {
            if rewrite_segments {
                let content = primary_segment.content(final_text).to_string();
                let update = MessageRowUpdate {
                    content: Some(content),
                    status: Some(Some(status.to_owned())),
                    hidden: Some(hidden),
                };
                if let Err(e) = self
                    .repo
                    .update_message(&self.user_id, &self.conversation_id, &primary_segment.id, &update)
                    .await
                {
                    log_persist_error(&e, "Failed to rewrite finalized text segment");
                } else if !hidden {
                    write.visible_id = Some(&primary_segment.id);
                }
                write.overrides.push(FinalTextOverride {
                    segment: primary_segment.clone(),
                    text: final_text.to_owned(),
                    hidden,
                });

                for segment in text_segments.iter().skip(1) {
                    let hide_update = MessageRowUpdate {
                        content: None,
                        status: Some(Some(status.to_owned())),
                        hidden: Some(true),
                    };
                    if let Err(e) = self
                        .repo
                        .update_message(&self.user_id, &self.conversation_id, &segment.id, &hide_update)
                        .await
                    {
                        log_persist_error(&e, "Failed to hide superseded text segment");
                    }
                    write.overrides.push(FinalTextOverride {
                        segment: segment.clone(),
                        text: String::new(),
                        hidden: true,
                    });
                }
            } else {
                for segment in text_segments {
                    let status_update = MessageRowUpdate {
                        content: None,
                        status: Some(Some(status.to_owned())),
                        hidden: Some(false),
                    };
                    if let Err(e) = self
                        .repo
                        .update_message(&self.user_id, &self.conversation_id, &segment.id, &status_update)
                        .await
                    {
                        log_persist_error(&e, "Failed to finalize text segment status");
                        write.visible_id = None;
                    } else {
                        write.visible_id = Some(&segment.id);
                    }
                }
            }
        } else if !hidden {
            let created_at = now_ms();
            let row = MessageRow {
                id: self.msg_id.clone(),
                conversation_id: self.conversation_id.clone(),
                msg_id: Some(self.msg_id.clone()),
                r#type: "text".into(),
                // The segment write failed; its actual start/end are unavailable.
                content: json!({ "content": final_text }).to_string(),
                position: Some("left".into()),
                status: Some(status.to_owned()),
                hidden: false,
                created_at,
                backend_turn_id: self.current_backend_turn_id(),
            };
            if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
                log_persist_error(&e, "Failed to create final fallback message");
            }
        }

        write
    }

    #[tracing::instrument(skip_all)]
    pub async fn persist_error_tip(&self, data: &ErrorEventData) {
        if !self.allows_write(RuntimeWriteKind::TerminalFinalize) {
            return;
        }

        let content = json!({ "content": &data.message, "type": "error", "error": &data }).to_string();
        let row = MessageRow {
            id: ConversationService::mint_msg_id(),
            conversation_id: self.conversation_id.clone(),
            msg_id: None,
            r#type: "tips".into(),
            content,
            position: Some("left".into()),
            status: Some("error".into()),
            hidden: false,
            created_at: now_ms(),
            backend_turn_id: self.current_backend_turn_id(),
        };
        if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
            log_persist_error(&e, "Failed to store error message");
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn persist_tip(&self, data: &TipsEventData) {
        if !self.allows_write(RuntimeWriteKind::TerminalFinalize) {
            return;
        }

        let status = match data.tip_type {
            TipType::Error => "error",
            TipType::Success | TipType::Warning | TipType::Info => "finish",
        };
        // `supersedes_key` has to survive persistence too: on reload the history
        // is folded with the same merge the live stream uses, so without the key
        // a stalled turn's retry attempts come back as N stacked cards even
        // though the user only ever saw one counting up.
        let content = json!({
            "content": &data.content,
            "type": &data.tip_type,
            "code": &data.code,
            "params": &data.params,
            "supersedes_key": &data.supersedes_key,
        })
        .to_string();
        let row = MessageRow {
            id: ConversationService::mint_msg_id(),
            conversation_id: self.conversation_id.clone(),
            msg_id: None,
            r#type: "tips".into(),
            content,
            position: Some("left".into()),
            status: Some(status.into()),
            hidden: false,
            created_at: now_ms(),
            backend_turn_id: self.current_backend_turn_id(),
        };
        if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
            log_persist_error(&e, "Failed to store tip message");
        }
    }

    #[tracing::instrument(skip_all)]
    pub async fn persist_thinking_segment(&self, segment: ThinkingSegmentState, completed_at: i64) {
        // An empty segment should no longer be reachable: StreamRelay drops a
        // thinking chunk that has no text before it can open one (see the POLICY
        // note there). This stays as the second line of defense — persisting a
        // contentless row is what put a column of blank "thinking done · 0s" cards
        // into the reloaded view, so the storage layer refuses it too rather than
        // trusting every future caller to have filtered upstream.
        if segment.buffer.is_empty() {
            return;
        }
        if !self.allows_write(RuntimeWriteKind::AssistantThinkingFinalize) {
            return;
        }
        let content = json!({
            "content": segment.buffer,
            "status": "done",
            "started_at":segment.started_at,
            "completed_at":completed_at,
            "duration_ms": completed_at-segment.started_at,
        })
        .to_string();
        let row = MessageRow {
            id: segment.id.clone(),
            conversation_id: self.conversation_id.clone(),
            msg_id: Some(segment.id),
            r#type: "thinking".into(),
            content,
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: segment.started_at,
            backend_turn_id: self.current_backend_turn_id(),
        };
        if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
            log_persist_error(&e, "Failed to persist thinking message");
        }
    }

    // A fresh relay (including a between-turns workflow refresh) can be
    // continuing a saved call. Read it only on this adapter's first encounter.
    async fn recover_call<S: serde::de::DeserializeOwned + Copy>(
        &self,
        id: &str,
        kind: &str,
        path: &str,
        now: i64,
    ) -> Option<CallTime<S>> {
        match self
            .repo
            .get_message_by_msg_id(&self.user_id, &self.conversation_id, id, kind)
            .await
        {
            Ok(Some(row)) => Some(CallTime::from_row(&row, path, now)),
            Ok(None) => Some(CallTime::new(now)),
            Err(err) => {
                log_persist_error(&err, "Failed to recover tool timing");
                None
            }
        }
    }

    /// Persist a Gemini-style tool_call event.
    #[tracing::instrument(skip_all)]
    pub async fn persist_tool_call(
        &mut self,
        data: &mut aionui_ai_agent::protocol::events::tool_call::ToolCallEventData,
    ) {
        if !self.allows_write(RuntimeWriteKind::ToolCallPersist) {
            return;
        }
        if data.call_id.trim().is_empty() {
            warn!(
                tool = %data.name,
                status = ?data.status,
                "Skipping tool_call persistence because call_id is empty"
            );
            return;
        }

        let now = now_ms();
        let time = if let Some(time) = self.calls.get_mut(&data.call_id) {
            time
        } else {
            let Some(time) = self.recover_call(&data.call_id, "tool_call", "", now).await else {
                return;
            };
            self.calls.entry(data.call_id.clone()).or_insert(time)
        };
        time.stamp(
            now,
            data.status != ToolCallStatus::Running,
            &mut data.status,
            &mut data.started_at,
            &mut data.completed_at,
        );
        let status = match data.status {
            ToolCallStatus::Running => "work",
            ToolCallStatus::Completed => "finish",
            ToolCallStatus::Error => "error",
            // A cancelled call is terminal: the row must leave "work" so the
            // frontend spinner (hasRunningToolMessages) stops after interrupt.
            ToolCallStatus::Canceled => "finish",
        };
        let content = serde_json::to_string(data).unwrap_or_default();

        let row = MessageRow {
            id: time.row_id.clone().unwrap_or_else(|| data.call_id.clone()),
            conversation_id: self.conversation_id.clone(),
            msg_id: Some(data.call_id.clone()),
            r#type: "tool_call".into(),
            content,
            position: Some("left".into()),
            status: Some(status.to_owned()),
            hidden: false,
            created_at: time.start,
            backend_turn_id: self.current_backend_turn_id(),
        };
        if let Err(e) = self.repo.upsert_message(&self.user_id, &row).await {
            error!(
                call_id = %data.call_id,
                tool = %data.name,
                status,
                error = %ErrorChain(&e),
                "Failed to upsert tool_call message"
            );
        } else {
            debug!(
                call_id = %data.call_id,
                tool = %data.name,
                status,
                "Upserted tool_call message"
            );
        }
    }

    /// Persist a plan / to-do snapshot.
    ///
    /// One row per turn (`plan:{msg_id}`), upserted: a plan is a
    /// FULL-REPLACEMENT snapshot (ACP spec — "the Agent MUST send a complete
    /// list of all plan entries in each update"), so every frame overwrites the
    /// previous entries instead of stacking rows.
    ///
    /// `msg_id` stores the BARE turn msg_id, not the `plan:` form: the live WS
    /// frame carries the bare id, and the renderer dedupes history against live
    /// frames on `${type}:${msg_id}`. Storing the prefixed form here would make
    /// a reloaded conversation show one live card plus one history card.
    ///
    /// Gated as `ToolCallPersist` — the same "mid-turn content write" lifecycle
    /// class; a plan needs no gating rule of its own.
    #[tracing::instrument(skip_all)]
    pub async fn persist_plan(
        &self,
        data: &aionui_ai_agent::protocol::events::session_updates::PlanEventData,
        turn_id: &str,
    ) {
        if !self.allows_write(RuntimeWriteKind::ToolCallPersist) {
            return;
        }

        // `turn_id` rides INSIDE the content JSON: the column set is fixed and
        // this feature deliberately ships without a migration. The frontend
        // gates the plan bar on it matching the running turn, so a finished
        // turn's checklist cannot linger over the next one.
        let mut value = serde_json::to_value(data).unwrap_or_default();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("turn_id".into(), serde_json::Value::String(turn_id.to_owned()));
        }
        let content = value.to_string();

        let row = MessageRow {
            id: format!("plan:{}", self.msg_id),
            conversation_id: self.conversation_id.clone(),
            msg_id: Some(self.msg_id.clone()),
            r#type: "plan".into(),
            content,
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: now_ms(),
            backend_turn_id: self.current_backend_turn_id(),
        };

        if let Err(e) = self.repo.upsert_message(&self.user_id, &row).await {
            log_persist_error(&e, "Failed to upsert plan message");
        }
    }

    /// Persist an ACP (Claude CLI) tool call event.
    #[tracing::instrument(skip_all)]
    pub async fn persist_acp_tool_call(
        &mut self,
        data: &mut aionui_ai_agent::protocol::events::tool_call::AcpToolCallEventData,
    ) {
        if !self.allows_write(RuntimeWriteKind::AcpToolCallPersist) {
            return;
        }
        let update = &mut data.update;
        let now = now_ms();
        let tool_call_id = &update.tool_call_id;
        let time = if let Some(time) = self.acp_calls.get_mut(tool_call_id) {
            time
        } else {
            let Some(time) = self.recover_call(tool_call_id, "acp_tool_call", "/update", now).await else {
                return;
            };
            self.acp_calls.entry(tool_call_id.clone()).or_insert(time)
        };
        time.stamp(
            now,
            matches!(
                update.status,
                Some(AcpToolCallStatus::Completed | AcpToolCallStatus::Failed)
            ),
            &mut update.status,
            &mut update.started_at,
            &mut update.completed_at,
        );
        let tool_call_id = &data.update.tool_call_id;
        let status = match data.update.status {
            Some(AcpToolCallStatus::Pending) | None => "work",
            Some(AcpToolCallStatus::InProgress) => "work",
            Some(AcpToolCallStatus::Completed) => "finish",
            Some(AcpToolCallStatus::Failed) => "error",
        };

        let mut value = serde_json::to_value(&*data).unwrap_or_default();
        normalize_keys_to_snake_case(&mut value);
        let content = value.to_string();

        let row = MessageRow {
            id: time.row_id.clone().unwrap_or_else(|| tool_call_id.clone()),
            conversation_id: self.conversation_id.clone(),
            msg_id: Some(tool_call_id.clone()),
            r#type: "acp_tool_call".into(),
            content,
            position: Some("left".into()),
            status: Some(status.to_owned()),
            hidden: false,
            created_at: time.start,
            backend_turn_id: self.current_backend_turn_id(),
        };
        if let Err(e) = self.repo.upsert_message(&self.user_id, &row).await {
            error!(error = %ErrorChain(&e), "Failed to upsert acp_tool_call message");
        }
    }

    /// Apply a STATUS-ONLY settle to an EXISTING tool_call row, if any.
    ///
    /// Returns whether the row existed. Never inserts: a `settle_only` frame is
    /// the pump settling a card it has no memory of (post-resume), and the same
    /// unknown-terminal shape also fires for workflow-internal refs that never
    /// had a row — inserting for those would conjure junk cards.
    #[tracing::instrument(skip_all)]
    pub async fn settle_tool_call_if_present(
        &mut self,
        data: &mut aionui_ai_agent::protocol::events::tool_call::ToolCallEventData,
    ) -> bool {
        let existing = match self
            .repo
            .get_message_by_msg_id(&self.user_id, &self.conversation_id, &data.call_id, "tool_call")
            .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                debug!(call_id = %data.call_id, "settle-only frame for a row that does not exist; dropped");
                return false;
            }
            Err(err) => {
                log_persist_error(&err, "Failed to read tool_call for settle-only frame");
                return false;
            }
        };
        self.calls
            .entry(data.call_id.clone())
            .or_insert_with(|| CallTime::from_row(&existing, "", now_ms()));
        self.persist_tool_call(data).await;
        true
    }

    /// Persist a tool_group event (array of tool summaries).
    #[tracing::instrument(skip_all)]
    pub async fn persist_tool_group(&mut self, entries: &mut [ToolGroupEntry]) {
        if !self.allows_write(RuntimeWriteKind::ToolGroupPersist) {
            return;
        }
        let now = now_ms();
        let group_id = entries
            .first()
            .map(|e| e.call_id.clone())
            .unwrap_or_else(ConversationService::mint_msg_id);

        let existing = match self
            .repo
            .get_message_by_msg_id(&self.user_id, &self.conversation_id, &group_id, "tool_group")
            .await
        {
            Ok(row) => row,
            Err(err) => {
                log_persist_error(&err, "Failed to recover tool_group timing");
                return;
            }
        };

        // A group is a full snapshot. SQLite replaces arrays, so recover the
        // individual clocks by call_id before serializing the next snapshot.
        if let Some(row) = &existing {
            let previous = match serde_json::from_str::<Vec<ToolGroupEntry>>(&row.content) {
                Ok(entries) => entries,
                Err(err) => {
                    warn!(error = %err, "Invalid stored tool_group; leaving it intact");
                    return;
                }
            };
            for prev in previous {
                let start =
                    prev.started_at
                        .filter(|n| *n > 0)
                        .unwrap_or(if row.created_at > 0 { row.created_at } else { now });
                let time = self
                    .group_calls
                    .entry(prev.call_id)
                    .or_insert_with(|| CallTime::new(start));
                time.start = time.start.min(start);
                if let Some(end) = prev.completed_at.filter(|n| *n >= time.start) {
                    time.end.get_or_insert(end);
                }
                if prev.status.is_terminal() {
                    time.terminal.get_or_insert(prev.status);
                }
            }
        }
        for entry in entries.iter_mut() {
            let time = self
                .group_calls
                .entry(entry.call_id.clone())
                .or_insert_with(|| CallTime::new(now));
            time.stamp(
                now,
                entry.status.is_terminal(),
                &mut entry.status,
                &mut entry.started_at,
                &mut entry.completed_at,
            );
        }
        let all_done = entries.iter().all(|e| e.status.is_terminal());
        let status = if all_done { "finish" } else { "work" };
        let content = serde_json::to_string(entries).unwrap_or_default();
        let created_at = entries.first().and_then(|e| e.started_at).unwrap_or(now);
        if let Some(row) = existing {
            let update = MessageRowUpdate {
                content: Some(content),
                status: Some(Some(status.to_owned())),
                hidden: None,
            };
            if let Err(e) = self
                .repo
                .update_message(&self.user_id, &self.conversation_id, &row.id, &update)
                .await
            {
                error!(error = %ErrorChain(&e), "Failed to update tool_group message");
            }
        } else {
            let row = MessageRow {
                id: group_id.clone(),
                conversation_id: self.conversation_id.clone(),
                msg_id: Some(group_id),
                r#type: "tool_group".into(),
                content,
                position: Some("left".into()),
                status: Some(status.to_owned()),
                hidden: false,
                created_at,
                backend_turn_id: self.current_backend_turn_id(),
            };
            if let Err(e) = self.repo.insert_message(&self.user_id, &row).await {
                error!(error = %ErrorChain(&e), "Failed to persist tool_group message");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_ai_agent::protocol::events::tool_call::{AcpToolCallEventData, ToolCallEventData};
    use aionui_db::{Database, SqliteConversationRepository, init_database, init_database_memory};

    const USER: &str = "system_default_user";

    async fn create_parent(db: &Database) {
        sqlx::query("INSERT INTO conversations(id,user_id,name,type,created_at,updated_at) VALUES('conv',?,'test','gemini',1,1)")
            .bind(USER).execute(db.pool()).await.unwrap();
    }

    fn adapter(db: &Database) -> StreamPersistenceAdapter {
        StreamPersistenceAdapter::new(
            USER.into(),
            "conv".into(),
            "turn".into(),
            Arc::new(SqliteConversationRepository::new(db.pool().clone())),
            None,
        )
    }

    #[tokio::test]
    async fn failed_first_insert_retries_full_text_on_flush_or_finalize() {
        for flush in [false, true] {
            let db = init_database_memory().await.unwrap();
            let writer = adapter(&db);
            let mut segment = TextSegmentState {
                id: "segment".into(),
                buffer: "first".into(),
                created_at: 123,
                record_created: false,
                flush_counter: 0,
            };
            // Missing parent makes the first transactional insert fail.
            writer.flush_text_segment(&mut segment).await;
            assert!(!segment.record_created);
            create_parent(&db).await;
            segment.buffer.push_str(" second");
            if flush {
                writer.flush_text_segment(&mut segment).await;
                assert!(segment.record_created);
            }
            segment.buffer.push_str(" third");
            writer.finalize_text_segment(&segment, "finish").await.unwrap();
            let rows = sqlx::query_as::<_, MessageRow>("SELECT * FROM messages")
                .fetch_all(db.pool())
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, "segment");
            assert_eq!(rows[0].status.as_deref(), Some("finish"));
            assert_eq!(rows[0].created_at, 123);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&rows[0].content).unwrap()["content"],
                "first second third"
            );
        }
    }

    fn call(id: &str, status: &str) -> ToolCallEventData {
        serde_json::from_value(json!({"call_id":id,"status":status})).unwrap()
    }

    fn acp(status: &str) -> AcpToolCallEventData {
        serde_json::from_value(json!({"session_id":"s","update":{"sessionUpdate":"tool_call_update","tool_call_id":"acp","status":status}})).unwrap()
    }

    fn group(ids: &[&str]) -> Vec<ToolGroupEntry> {
        ids.iter()
            .map(|id| serde_json::from_value(json!({"call_id":id,"status":"Executing","name":"tool"})).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn restart_updates_legacy_row_ids_in_place_and_freezes_clocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restart.db");
        let db = init_database(&path).await.unwrap();
        create_parent(&db).await;
        let mut writer = adapter(&db);
        writer.persist_tool_call(&mut call("plain", "running")).await;
        writer.persist_acp_tool_call(&mut acp("in_progress")).await;
        let mut entries = group(&["g", "b", "c", "removed"]);
        entries[1].status = ToolGroupStatus::Success;
        writer.persist_tool_group(&mut entries).await;
        let mut legacy = call("legacy", "completed");
        writer.persist_tool_call(&mut legacy).await;
        sqlx::query("UPDATE messages SET id='physical-'||id, content=json_remove(content,'$.completed_at')")
            .execute(db.pool())
            .await
            .unwrap();
        drop(writer);
        db.pool().close().await;

        let db = init_database(&path).await.unwrap();
        let mut writer = adapter(&db);
        let mut plain = call("plain", "completed");
        assert!(writer.settle_tool_call_if_present(&mut plain).await);
        let mut remote = acp("completed");
        writer.persist_acp_tool_call(&mut remote).await;
        assert!(plain.completed_at.is_some() && remote.update.completed_at.is_some());
        let mut changed = group(&["g", "c", "new", "b"]);
        changed[1].status = ToolGroupStatus::Success;
        writer.persist_tool_group(&mut changed).await;
        assert_eq!(changed[3], entries[1]);
        assert_eq!(changed[1].started_at, entries[2].started_at);
        assert!(changed[1].completed_at.is_some() && changed[2].started_at.is_some());
        let mut old = call("legacy", "completed");
        writer.persist_tool_call(&mut old).await;
        assert_eq!(old.completed_at, None);
        drop(writer);
        db.pool().close().await;

        let db = init_database(&path).await.unwrap();
        let mut writer = adapter(&db);
        for (normal, other) in [("completed", "completed"), ("running", "in_progress")] {
            let mut replay = call("plain", normal);
            writer.persist_tool_call(&mut replay).await;
            assert_eq!(replay.status, ToolCallStatus::Completed);
            assert_eq!(replay.completed_at, plain.completed_at);
            let mut replay = acp(other);
            writer.persist_acp_tool_call(&mut replay).await;
            assert!(matches!(replay.update.status, Some(AcpToolCallStatus::Completed)));
            assert_eq!(replay.update.completed_at, remote.update.completed_at);
        }
        let rows = sqlx::query_as::<_, MessageRow>("SELECT * FROM messages")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(rows.len(), 4);
        for row in rows {
            let id = row.msg_id.as_deref().unwrap();
            assert_eq!(row.id, format!("physical-{id}"));
            let value: serde_json::Value = serde_json::from_str(&row.content).unwrap();
            if id == "g" {
                assert_eq!(value, json!(changed));
                continue;
            }
            assert_eq!(row.status.as_deref(), Some("finish"));
            let body = if id == "acp" { &value["update"] } else { &value };
            assert_eq!(body["started_at"], row.created_at);
            assert_eq!(body["status"], "completed");
            let expected = match id {
                "plain" => plain.completed_at,
                "acp" => remote.update.completed_at,
                "legacy" => None,
                _ => panic!("unexpected row"),
            };
            assert_eq!(body["completed_at"], json!(expected));
        }
        db.pool().close().await;
    }

    #[tokio::test]
    async fn timing_decode_failure_neither_overwrites_nor_inserts_on_settle() {
        let db = init_database_memory().await.unwrap();
        create_parent(&db).await;
        // Invalid UTF-8 fails SQLx decoding but leaves writes available.
        sqlx::query("INSERT INTO messages(id,conversation_id,msg_id,type,content,created_at) VALUES('plain','conv','plain','tool_call',CAST(x'ff' AS TEXT),1)")
            .execute(db.pool()).await.unwrap();
        let mut writer = adapter(&db);
        assert!(matches!(
            writer
                .repo
                .get_message_by_msg_id(USER, "conv", "plain", "tool_call")
                .await,
            Err(DbError::Query(sqlx::Error::ColumnDecode { .. }))
        ));
        let mut data = call("plain", "completed");
        writer.persist_tool_call(&mut data).await;
        assert!(data.started_at.is_none());
        assert!(!writer.settle_tool_call_if_present(&mut data).await);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT hex(content) FROM messages")
                .fetch_all(db.pool())
                .await
                .unwrap(),
            ["FF"]
        );
    }
}
