use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use aionui_ai_agent::AgentInstance;
use aionui_ai_agent::handoff_guard::{
    HandoffFileReservation, HandoffPathScope, HandoffTurnResult as HandoffFinish, VerifiedHandoffFile,
    reserve_handoff_file, verify_handoff_file,
};
use aionui_ai_agent::protocol::events::AgentStreamEvent;
use aionui_ai_agent::protocol::events::tool_call::{
    AcpToolCallContentItem, AcpToolCallKind, AcpToolCallStatus, ToolCallStatus, ToolGroupStatus,
};
use aionui_ai_agent::types::SendMessageData;
use aionui_api_types::{
    ContextHandoffState as HandoffState, ContextResetDiagnostic as Diagnostic, ContextResetReceipt,
};
use aionui_common::{AgentKillReason, AgentType, now_ms};
use aionui_db::models::{ConversationRow, MessageRow};
use serde_json::Value;
use tokio::sync::oneshot;

use super::{ConversationService, HANDOFF_INTERRUPTED, HandoffDispatch, display_handoff_path, handoff_display_path};
use crate::ConversationError;
use crate::runtime_persistence::RuntimeWriteKind;
use crate::runtime_state::{ContextOperation, ContextResetGuard};
use crate::session_context::is_auto_workspace;
use crate::stream_relay::{RelayTerminal, StreamRelay};

const HANDOFF_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const FILE_CHANGED: &str = "The handoff file changed or became unavailable.";
const READ_FAILED: &str = "The file read failed or permission was denied.";
const TURN_FAILED: &str = "The handoff turn ended with an error.";
const BINDING_FAILED: &str = "The handoff turn did not bind the new session.";

pub(super) struct SelectedHandoff<'a> {
    pub(super) file: VerifiedHandoffFile,
    pub(super) reservation: Option<HandoffFileReservation<'a>>,
}

impl ConversationService {
    /// Run the exclusive turn reserved by the team's slot coordinator.
    pub async fn run_team_context_handoff(
        &self,
        user_id: &str,
        id: &str,
        ticket: &aionui_db::AcpAnchorTicket,
        file: &VerifiedHandoffFile,
        role_prompt: &str,
    ) -> HandoffFinish {
        let Some(request_id) = ticket.request_id.as_deref() else {
            return HandoffFinish::Failed(BINDING_FAILED);
        };
        let Ok(guard) = self
            .runtime_state
            .begin_context_reset(id, ContextOperation::TeamHandoff, request_id)
        else {
            return HandoffFinish::Failed(HANDOFF_INTERRUPTED);
        };
        let Some(agent) = self.task_manager.get_task(id) else {
            return HandoffFinish::Failed("The handoff runtime is unavailable.");
        };
        if !agent.as_task().matches_anchor_attempt(ticket).await {
            return HandoffFinish::Failed(BINDING_FAILED);
        }
        if !file.is_unchanged() {
            return HandoffFinish::Failed(FILE_CHANGED);
        }
        let (finish, released) = self
            .run_context_handoff_turn(user_id, id, &guard, file, &agent, Some(role_prompt))
            .await;
        drop(guard);
        if let Some((turn_id, was_deleting)) = released {
            self.complete_released_turn(user_id, id, &turn_id, was_deleting).await;
        }
        finish
    }

    pub(super) fn verify_single_handoff<'a>(
        &'a self,
        conversation: &'a ConversationRow,
        path: Option<&str>,
    ) -> Result<Option<SelectedHandoff<'a>>, Diagnostic> {
        let Some(path) = path.map(Path::new) else {
            return Ok(None);
        };
        let extra: Value = serde_json::from_str(&conversation.extra).map_err(|_| Diagnostic::HandoffPathUnavailable)?;
        let agent_type = serde_json::from_value::<AgentType>(Value::String(conversation.r#type.clone()))
            .map_err(|_| Diagnostic::UnsupportedAgentType)?;
        if let Some(workspace) = extra["workspace"]
            .as_str()
            .filter(|path| !path.trim().is_empty())
            .map(Path::new)
            && !self.is_ephemeral_session_workspace(conversation, &agent_type, &extra, workspace)
        {
            let relative = relative_to_root(path, workspace)?;
            let file = verify_handoff_file(&relative, HandoffPathScope::ConversationWorkspace(workspace))?;
            return Ok(Some(SelectedHandoff {
                file,
                reservation: None,
            }));
        }

        let mut error = Diagnostic::HandoffPathOutsideAllowedRoots;
        for root in self.handoff_instance_roots() {
            let relative = match relative_to_root(path, &root.join("tmp").join("handoffs")) {
                Ok(relative) => relative,
                Err(Diagnostic::HandoffPathOutsideAllowedRoots) => continue,
                Err(error) => return Err(error),
            };
            let relative = if path.is_absolute() {
                &relative
            } else {
                relative
                    .strip_prefix(Path::new("tmp").join("handoffs"))
                    .unwrap_or(&relative)
            };
            let scope = HandoffPathScope::ConversationWithoutWorkspace {
                instance_data_dir: root,
                conversation_id: &conversation.id,
                ownership: &self.runtime_state.handoff_ownership,
            };
            match reserve_handoff_file(relative, scope) {
                Ok((file, reservation)) => return Ok(Some(SelectedHandoff { file, reservation })),
                Err(Diagnostic::HandoffPathUnavailable) if !path.is_absolute() => {
                    error = Diagnostic::HandoffPathUnavailable;
                }
                Err(error) => return Err(error),
            }
        }
        Err(error)
    }

    fn handoff_instance_roots(&self) -> impl Iterator<Item = &Path> {
        let parent = self.data_dir.as_deref().and_then(|data_dir| {
            data_dir
                .file_name()?
                .eq_ignore_ascii_case("aionui")
                .then_some(data_dir.parent()?)
        });
        std::iter::once(self.data_dir.as_deref().unwrap_or(&self.workspace_root)).chain(parent)
    }

    fn is_ephemeral_session_workspace(
        &self,
        conversation: &ConversationRow,
        agent_type: &AgentType,
        extra: &Value,
        workspace: &Path,
    ) -> bool {
        if is_auto_workspace(
            &self.workspace_root,
            &conversation.id,
            agent_type,
            extra.get("backend"),
            workspace,
        ) {
            return true;
        }
        workspace
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(&format!("-temp-{}", conversation.id)))
            && self
                .handoff_instance_roots()
                .chain([self.workspace_root.as_path(), std::env::temp_dir().as_path()])
                .any(|root| workspace_within_root(workspace, root))
    }

    pub(super) fn commit_handoff_selection(&self, id: &str, handoff: Option<&mut SelectedHandoff<'_>>) {
        if let Some(reservation) = handoff.and_then(|handoff| handoff.reservation.take()) {
            reservation.commit_replacing_previous();
        } else {
            self.runtime_state.handoff_ownership.release_conversation(id);
        }
    }

    pub(super) async fn dispatch_context_handoff(
        &self,
        dispatch: HandoffDispatch<'_>,
        mut handoff: SelectedHandoff<'_>,
        agent: AgentInstance,
    ) -> Result<ContextResetReceipt, ConversationError> {
        let HandoffDispatch {
            user_id,
            id,
            guard,
            ticket,
            retry_key,
            record_selection,
        } = dispatch;

        self.update_context_handoff(user_id, id, &guard, ticket, |reset, _| {
            if record_selection {
                reset.record_handoff_file(&handoff);
                reset.retry_key_in_flight = retry_key.map(str::to_owned);
            }
            reset.transition(HandoffState::Dispatched, None)
        })
        .await?;
        if record_selection {
            self.commit_handoff_selection(id, Some(&mut handoff));
        }

        let handoff = handoff.file;
        let (finish, released) = if handoff.is_unchanged() {
            self.run_context_handoff_turn(user_id, id, &guard, &handoff, &agent, None)
                .await
        } else {
            (HandoffFinish::Failed(FILE_CHANGED), None)
        };
        let result = async {
            let receipt = self
                .update_context_handoff(user_id, id, &guard, ticket, |reset, row| {
                    reset.settle_retry_key();
                    match finish {
                        HandoffFinish::Failed(reason) => {
                            reset.transition(HandoffState::FailedAwaitingRetry, Some(reason))
                        }
                        HandoffFinish::Read | HandoffFinish::Unconfirmed if reset.bound_session_id(row).is_none() => {
                            reset.transition(HandoffState::FailedAwaitingRetry, Some(BINDING_FAILED))
                        }
                        HandoffFinish::Read => reset.transition(HandoffState::VersionRead, None),
                        HandoffFinish::Unconfirmed => reset.transition(HandoffState::PendingProbeConfirmation, None),
                    }
                })
                .await?;
            if receipt.new_backend_session_id.is_none() {
                self.revoke_acp_anchor_attempt(user_id, id, ticket).await?;
            }
            Ok(receipt)
        }
        .await;
        // The completion snapshot must reflect the settled handoff and the released reset guard.
        drop(guard);
        if let Some((turn_id, was_deleting)) = released {
            self.complete_released_turn(user_id, id, &turn_id, was_deleting).await;
        }
        result
    }

    async fn run_context_handoff_turn(
        &self,
        user_id: &str,
        id: &str,
        guard: &ContextResetGuard<'_>,
        handoff: &VerifiedHandoffFile,
        agent: &AgentInstance,
        team_role_prompt: Option<&str>,
    ) -> (HandoffFinish, Option<(String, bool)>) {
        let turn_id = Self::mint_turn_id();
        let Ok(mut claim) = self.runtime_state.try_claim_handoff_turn(guard, &turn_id) else {
            return (HandoffFinish::Failed(HANDOFF_INTERRUPTED), None);
        };
        let prompt_msg_id = Self::mint_msg_id();
        let response_msg_id = Self::mint_msg_id();
        let path = Value::String(handoff_display_path(handoff));
        let mut content = format!(
            "Context handoff. Use a read-only file-reading tool to read the file at this JSON-encoded path: {path}. Use the document to restore context for subsequent messages. Keep the current permission mode and leave the file unchanged."
        );
        let proof = handoff_confirmation(handoff);
        if let Some(proof) = &proof {
            content.push_str("\nAfter reading, acknowledge this version with a line starting HANDOFF_CONFIRMATION: followed by the JSON-encoded ");
            content.push_str(proof.line_instruction);
            content.push('.');
        }
        if let Some(role_prompt) = team_role_prompt {
            content = format!("{role_prompt}\n\n{content}");
        }
        let message = MessageRow {
            id: prompt_msg_id.clone(),
            conversation_id: id.to_owned(),
            msg_id: Some(prompt_msg_id),
            r#type: "text".into(),
            content: serde_json::json!({ "content": content }).to_string(),
            position: Some("right".into()),
            status: Some("finish".into()),
            hidden: true,
            created_at: now_ms(),
            backend_turn_id: None,
        };
        if !self.runtime_persistence().allows(id, RuntimeWriteKind::UserMessage)
            || self.conversation_repo.insert_message(user_id, &message).await.is_err()
        {
            return (HandoffFinish::Failed("Could not record the handoff turn."), None);
        }

        let relay = StreamRelay::new(
            id.to_owned(),
            response_msg_id.clone(),
            turn_id.clone(),
            user_id.to_owned(),
            self.conversation_repo.clone(),
            self.broadcaster.clone(),
        )
        .with_runtime_state(self.runtime_state.clone())
        .with_persistence(self.runtime_persistence())
        .with_turn_completion(false);
        let rx = agent.subscribe();
        let (send_error, send_error_rx) = oneshot::channel();
        let send = async {
            if let Err(error) = agent
                .send_message(SendMessageData {
                    content,
                    msg_id: response_msg_id.clone(),
                    turn_id: Some(turn_id.clone()),
                    files: Vec::new(),
                    inject_skills: Vec::new(),
                })
                .await
            {
                let _ = send_error.send(error);
            }
        };
        let mut evidence = HandoffEvidence::new(handoff, agent.workspace());
        evidence.confirmation = proof;
        let result = {
            let mut observe = |event: &AgentStreamEvent| evidence.observe(event);
            let consume = relay.consume_with_observer(rx, send_error_rx, &mut observe);
            let run = async { tokio::join!(send, consume).1 };
            tokio::select! {
                biased;
                _ = guard.interrupted() => Err(HANDOFF_INTERRUPTED),
                _ = self.runtime_state.wait_for_retry_interruption(id, &turn_id) => Err("The handoff turn was cancelled."),
                outcome = tokio::time::timeout(HANDOFF_TIMEOUT, run) => outcome.map_err(|_| "The handoff turn timed out."),
            }
        };
        let result = match result {
            Ok(outcome) if outcome.attempt.needs_auth => HandoffFinish::Failed("The agent needs to sign in."),
            Ok(outcome) if outcome.terminal == RelayTerminal::Finish && agent.as_task().turn_finished_normally() => {
                evidence.finish()
            }
            Ok(outcome)
                if team_role_prompt.is_some()
                    && (outcome.terminal == RelayTerminal::ChannelClosed
                        || outcome.terminal.code()
                            == Some(aionui_api_types::AgentErrorCode::UserAgentDisconnected)) =>
            {
                // Release the dead runtime so Retry can open the same pinned
                // backend session. The backend anchor is untouched.
                if let Some(stop) =
                    self.task_manager
                        .kill_matching_task_and_wait(id, agent, Some(AgentKillReason::AgentErrorRecovery))
                    && stop.await.is_err()
                {
                    tracing::warn!(
                        conversation_id = id,
                        "Could not confirm disconnected handoff runtime shutdown"
                    );
                }
                HandoffFinish::Failed("The agent disconnected during the handoff.")
            }
            Ok(_) => HandoffFinish::Failed(TURN_FAILED),
            Err(reason) => {
                if guard.ensure_active().is_ok() {
                    if let Some(stop) = self.task_manager.kill_matching_task_and_wait(
                        id,
                        agent,
                        Some(AgentKillReason::AgentErrorRecovery),
                    ) && stop.await.is_err()
                    {
                        tracing::warn!(conversation_id = id, "Could not confirm handoff task shutdown");
                    }
                    self.broadcast_turn_settled_without_relay(user_id, id, &turn_id, &response_msg_id);
                }
                HandoffFinish::Failed(reason)
            }
        };
        let was_deleting = claim.release();
        (result, Some((turn_id, was_deleting)))
    }
}

fn workspace_within_root(workspace: &Path, root: &Path) -> bool {
    (!workspace.components().any(|part| matches!(part, Component::ParentDir))
        && strip_handoff_root(workspace, root).is_some())
        || workspace
            .canonicalize()
            .ok()
            .zip(root.canonicalize().ok())
            .is_some_and(|(workspace, root)| strip_handoff_root(&workspace, &root).is_some())
}

fn relative_to_root(path: &Path, root: &Path) -> Result<PathBuf, Diagnostic> {
    if path.components().any(|part| matches!(part, Component::ParentDir)) {
        return Err(Diagnostic::HandoffPathOutsideAllowedRoots);
    }
    if !path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let root = std::path::absolute(root).map_err(|_| Diagnostic::HandoffPathUnavailable)?;
    strip_handoff_root(path, &root)
        .or_else(|| {
            root.canonicalize()
                .ok()
                .and_then(|root| strip_handoff_root(path, &root))
        })
        .ok_or(Diagnostic::HandoffPathOutsideAllowedRoots)
}

fn strip_handoff_root(path: &Path, root: &Path) -> Option<PathBuf> {
    let path = display_handoff_path(path);
    let root = display_handoff_path(root);
    let mut path_parts = path.components();
    root.components()
        .all(|root_part| path_parts.next().is_some_and(|part| same_component(part, root_part)))
        .then(|| path_parts.as_path().to_owned())
}

fn same_component(left: Component<'_>, right: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

struct HandoffConfirmation<'a> {
    line: &'a str,
    bom_line: Option<&'a str>,
    line_instruction: &'static str,
}

fn handoff_confirmation(file: &VerifiedHandoffFile) -> Option<HandoffConfirmation<'_>> {
    const PREFERRED_LINE_BYTES: std::ops::RangeInclusive<usize> = 24..=2048;
    let raw = file.content_utf8.as_str();
    let content = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let lines = || content.lines().map(str::trim).filter(|line| !line.is_empty());
    let is_separator = |line: &str| line.chars().all(|ch| ch.is_ascii_punctuation() || ch.is_whitespace());
    let first = lines().next()?;
    let last = lines().next_back()?;
    let (line, line_instruction) = if PREFERRED_LINE_BYTES.contains(&last.len()) && !is_separator(last) {
        (
            last,
            "last nonempty line of the document, with surrounding whitespace trimmed",
        )
    } else if PREFERRED_LINE_BYTES.contains(&first.len()) && !is_separator(first) {
        (
            first,
            "first nonempty line of the document, with surrounding whitespace trimmed",
        )
    } else if is_separator(last) {
        (
            lines().find(|line| line.chars().any(char::is_alphanumeric))?,
            "first line of the document containing a letter or digit, with surrounding whitespace trimmed",
        )
    } else {
        (
            last,
            "last nonempty line of the document, with surrounding whitespace trimmed",
        )
    };
    // Readers may expose the UTF-8 signature when quoting the first physical line.
    let bom_line = raw.lines().next().map(str::trim_end).filter(|first| {
        first
            .strip_prefix('\u{feff}')
            .is_some_and(|text| text.trim_start() == line)
    });
    (line.len() <= *PREFERRED_LINE_BYTES.end()).then_some(HandoffConfirmation {
        line,
        bom_line,
        line_instruction,
    })
}

#[derive(Default)]
struct ReadCall {
    title: Option<String>,
    kind: Option<AcpToolCallKind>,
    is_read: bool,
    disqualified: bool,
    command_execution: bool,
    command_failed: bool,
    read_result: Option<bool>,
    paths: Vec<PathBuf>,
    locations: Vec<PathBuf>,
}

impl ReadCall {
    fn refresh_read_eligibility(&mut self) {
        if self.disqualified {
            self.is_read = false;
            return;
        }
        self.is_read = if self.command_execution {
            !self.paths.is_empty()
        } else {
            self.title.as_deref().is_some_and(|title| {
                is_read_tool(title)
                    || (is_agy_file_title(title)
                        && (matches!(self.kind, Some(AcpToolCallKind::Read)) || !self.paths.is_empty()))
            })
        };
    }

    fn observe_tool_payload(&mut self, payload: &Value, workspace: &Path) {
        self.command_failed |= payload
            .get("exitCode")
            .is_some_and(|code| !code.is_null() && code.as_i64() != Some(0));
        if payload["type"] == "commandExecution" {
            if !self.command_execution {
                self.command_execution = true;
                self.paths.clear();
                self.locations.clear();
            }
            if has_disqualifying_fields(payload, true) {
                self.disqualified = true;
            } else if payload.get("commandActions").is_some() || payload.get("command").is_some() {
                if let Some(paths) = command_execution_paths(payload, workspace) {
                    push_unique_paths(&mut self.paths, paths);
                } else {
                    self.disqualified = true;
                }
            }
        } else if has_disqualifying_tool_fields(payload) {
            self.disqualified = true;
        } else if !self.command_execution {
            push_unique_paths(&mut self.paths, tool_paths(payload));
        }
    }
}

struct HandoffEvidence<'a> {
    file: &'a VerifiedHandoffFile,
    workspace: &'a Path,
    target: PathBuf,
    requested: PathBuf,
    calls: HashMap<String, ReadCall>,
    started: bool,
    steps_failed_notice: bool,
    file_changed: bool,
    confirmation: Option<HandoffConfirmation<'a>>,
    response: String,
    response_starts_mid_line: bool,
}

impl<'a> HandoffEvidence<'a> {
    fn new(file: &'a VerifiedHandoffFile, workspace: &'a str) -> Self {
        Self {
            file,
            workspace: Path::new(workspace),
            target: display_handoff_path(&file.canonical_path),
            requested: display_handoff_path(&file.requested_path),
            calls: HashMap::new(),
            started: false,
            steps_failed_notice: false,
            file_changed: false,
            confirmation: None,
            response: String::new(),
            response_starts_mid_line: false,
        }
    }

    fn append_response(&mut self, text: &str) {
        const MAX_RESPONSE_BYTES: usize = 32768;
        let text = if text.len() > MAX_RESPONSE_BYTES {
            let start = text.ceil_char_boundary(text.len() - MAX_RESPONSE_BYTES);
            self.response_starts_mid_line = text.as_bytes()[start - 1] != b'\n';
            self.response.clear();
            &text[start..]
        } else {
            text
        };
        self.response.push_str(text);
        if self.response.len() > MAX_RESPONSE_BYTES {
            let start = self
                .response
                .ceil_char_boundary(self.response.len() - MAX_RESPONSE_BYTES);
            self.response_starts_mid_line = self.response.as_bytes()[start - 1] != b'\n';
            self.response.drain(..start);
        }
    }

    fn observe(&mut self, event: &AgentStreamEvent) {
        if matches!(event, AgentStreamEvent::Start(_)) {
            self.started = true;
        } else if self.started {
            if matches!(
                event,
                AgentStreamEvent::SegmentBreak
                    | AgentStreamEvent::ToolCall(_)
                    | AgentStreamEvent::AcpToolCall(_)
                    | AgentStreamEvent::ToolGroup(_)
                    | AgentStreamEvent::Thinking(_)
            ) && !self.response.is_empty()
                && !self.response.ends_with('\n')
            {
                self.append_response("\n");
            }
            match event {
                AgentStreamEvent::Text(text) if self.confirmation.is_some() => {
                    self.append_response(&text.content);
                }
                AgentStreamEvent::ToolCall(call) => {
                    let pending = self.calls.entry(call.call_id.clone()).or_default();
                    if !call.name.is_empty() {
                        if is_disqualifying_tool_name(&call.name) {
                            pending.disqualified = true;
                        }
                        pending.title = Some(call.name.clone());
                    }
                    pending.observe_tool_payload(&call.args, self.workspace);
                    if let Some(input) = call.input.as_ref() {
                        pending.observe_tool_payload(input, self.workspace);
                        if !pending.command_execution
                            && let Some(locations) = input["locations"].as_array()
                        {
                            push_unique_paths(
                                &mut pending.locations,
                                locations.iter().filter_map(Value::as_str).map(normalize_tool_path),
                            );
                        }
                    }
                    pending.refresh_read_eligibility();
                    match call.status {
                        ToolCallStatus::Completed => self.complete(&call.call_id, true),
                        ToolCallStatus::Error | ToolCallStatus::Canceled => self.complete(&call.call_id, false),
                        ToolCallStatus::Running => {}
                    }
                }
                AgentStreamEvent::AcpToolCall(call) => {
                    let call = &call.update;
                    let pending = self.calls.entry(call.tool_call_id.clone()).or_default();
                    if matches!(call.kind, Some(AcpToolCallKind::Edit | AcpToolCallKind::Execute))
                        || call.content.as_ref().is_some_and(|items| {
                            items
                                .iter()
                                .any(|item| matches!(item, AcpToolCallContentItem::Diff { .. }))
                        })
                    {
                        pending.disqualified = true;
                    }
                    if let Some(kind) = call.kind {
                        pending.kind = Some(kind);
                    }
                    // The SDK adapter groups search tools under the read kind for display.
                    // Require a file-reading tool title before counting its locations.
                    if let Some(title) = &call.title
                        && !title.is_empty()
                    {
                        if is_disqualifying_tool_name(title) {
                            pending.disqualified = true;
                        }
                        pending.title = Some(title.clone());
                    }
                    if let Some(input) = &call.raw_input {
                        if has_disqualifying_tool_fields(input) {
                            pending.disqualified = true;
                        }
                        push_unique_paths(&mut pending.paths, tool_paths(input));
                    }
                    if let Some(locations) = &call.locations {
                        push_unique_paths(
                            &mut pending.locations,
                            locations.iter().map(|location| normalize_tool_path(&location.path)),
                        );
                    }
                    pending.refresh_read_eligibility();
                    match call.status {
                        Some(AcpToolCallStatus::Completed) => self.complete(&call.tool_call_id, true),
                        Some(AcpToolCallStatus::Failed) => self.complete(&call.tool_call_id, false),
                        _ => {}
                    }
                }
                AgentStreamEvent::ToolGroup(group) => {
                    for entry in group {
                        match entry.status {
                            ToolGroupStatus::Success => self.complete(&entry.call_id, true),
                            ToolGroupStatus::Error | ToolGroupStatus::Canceled => self.complete(&entry.call_id, false),
                            _ => {}
                        }
                    }
                }
                AgentStreamEvent::Tips(tip)
                    if tip.code.as_deref() == Some("ANTIGRAVITY_STEPS_FAILED")
                        || matches!(tip.tip_type, aionui_ai_agent::protocol::events::TipType::Error) =>
                {
                    self.steps_failed_notice = true;
                }
                _ => {}
            }
        }
    }

    fn matches_target_path(&self, raw_path: &Path) -> Option<PathBuf> {
        let opened_path = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            self.workspace.join(raw_path)
        };
        let display = display_handoff_path(&opened_path);
        [&self.target, &self.requested]
            .iter()
            .any(|target| {
                let mut target = target.components();
                display
                    .components()
                    .all(|part| target.next().is_some_and(|expected| same_component(part, expected)))
                    && target.next().is_none()
            })
            .then_some(opened_path)
    }

    fn complete(&mut self, id: &str, success: bool) {
        let Some(call) = self.calls.get(id).filter(|call| call.is_read && !call.disqualified) else {
            return;
        };
        let success = success && !call.command_failed && call.read_result != Some(false);
        let mut result = None;
        for path in call.paths.iter().chain(&call.locations) {
            if let Some(opened_path) = self.matches_target_path(path) {
                result = Some(success);
                if success && !self.file.matches_read_path(&opened_path) {
                    self.file_changed = true;
                }
            }
        }
        if let Some(call) = self.calls.get_mut(id) {
            call.read_result = result;
        }
    }

    fn finish(&self) -> HandoffFinish {
        let mut reads = self.calls.values().filter(|call| call.is_read && !call.disqualified);
        let saw_read = reads.clone().any(|call| call.read_result == Some(true));
        let read_failed = reads.clone().any(|call| call.read_result == Some(false));
        let dangling_target_read = reads.any(|call| {
            call.read_result.is_none()
                && call
                    .locations
                    .iter()
                    .chain(&call.paths)
                    .any(|path| self.matches_target_path(path).is_some())
        });
        if self.file_changed || !self.file.is_unchanged() {
            HandoffFinish::Failed(FILE_CHANGED)
        } else if saw_read {
            HandoffFinish::Read
        } else if read_failed || (self.steps_failed_notice && dangling_target_read) {
            HandoffFinish::Failed(READ_FAILED)
        } else if self.confirmation.as_ref().is_some_and(|proof| {
            self.response
                .lines()
                .skip(usize::from(self.response_starts_mid_line))
                .any(|line| confirmation_matches(line, proof))
        }) {
            HandoffFinish::Read
        } else {
            HandoffFinish::Unconfirmed
        }
    }
}

fn confirmation_matches(line: &str, proof: &HandoffConfirmation<'_>) -> bool {
    let line = line.trim();
    let line = line
        .strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
        .unwrap_or(line);
    line.trim()
        .strip_prefix("HANDOFF_CONFIRMATION:")
        .and_then(|payload| serde_json::from_str::<String>(payload).ok())
        .is_some_and(|line| line == proof.line || Some(line.as_str()) == proof.bom_line)
}

fn command_execution_paths(payload: &Value, workspace: &Path) -> Option<Vec<PathBuf>> {
    let cwd = payload["cwd"]
        .as_str()
        .filter(|cwd| !cwd.trim().is_empty())
        .map(|cwd| workspace.join(cwd));
    let cwd = cwd.as_deref().unwrap_or(workspace);
    let command = match payload.get("command") {
        Some(command) => Some(command.as_str()?),
        None => None,
    };
    let actions = match payload.get("commandActions") {
        Some(actions) => actions.as_array()?.as_slice(),
        None => &[],
    };
    if !actions.is_empty() && actions.iter().all(|action| action["type"] == "read") {
        // The adapter supplies the parsed paths. Check the original shell text too
        // when present, since redirections and other side effects must not count.
        if command.is_some_and(|command| !structured_read_command(command)) {
            return None;
        }
        return actions
            .iter()
            .map(|action| {
                if has_disqualifying_fields(action, true)
                    || action["command"]
                        .as_str()
                        .is_some_and(|command| !structured_read_command(command))
                {
                    return None;
                }
                let path = action["path"].as_str().filter(|path| !path.trim().is_empty())?;
                Some(cwd.join(path))
            })
            .collect();
    }

    let inner = match actions {
        [] => None,
        [action] if action["type"] == "unknown" && !has_disqualifying_fields(action, true) => {
            action["command"].as_str()
        }
        _ => return None,
    };
    let path = cwd.join(single_read_path(inner.or(command)?)?);
    if let (Some(_), Some(outer)) = (inner, command)
        && cwd.join(single_read_path(outer)?) != path
    {
        return None;
    }
    Some(vec![path])
}

fn shell_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if let Some(quote) = text.chars().next().filter(|ch| matches!(ch, '\'' | '"')) {
        let (word, rest) = text[1..].split_once(quote)?;
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some((word, rest));
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (end > 0).then_some(text.split_at(end))
}

fn shell_body(command: &str) -> Option<Cow<'_, str>> {
    let (program, mut rest) = shell_word(command)?;
    let shell = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let command_flag = match shell.as_str() {
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => "-command",
        "sh" | "bash" | "zsh" => {
            let (flag, rest) = shell_word(rest)?;
            return if matches!(flag, "-c" | "-lc") {
                shell_script_argument(rest)
            } else {
                None
            };
        }
        _ => return Some(Cow::Borrowed(command)),
    };
    while let Some((flag, tail)) = shell_word(rest) {
        if flag.eq_ignore_ascii_case(command_flag) {
            return shell_script_argument(tail);
        }
        if !matches!(
            flag.to_ascii_lowercase().as_str(),
            "-noprofile" | "-noninteractive" | "-nologo"
        ) {
            break;
        }
        rest = tail;
    }
    None
}

fn shell_script_argument(text: &str) -> Option<Cow<'_, str>> {
    let text = text.trim();
    let quote = text.chars().next().filter(|ch| matches!(ch, '\'' | '"'))?;
    let script = text.strip_prefix(quote)?.strip_suffix(quote)?;
    if !script.contains(quote) {
        Some(Cow::Borrowed(script))
    } else if quote == '"'
        && script
            .rsplit('"')
            .skip(1)
            .all(|part| part.ends_with('\\') && !part.ends_with("\\\\"))
    {
        Some(Cow::Owned(script.replace("\\\"", "\"")))
    } else {
        None
    }
}

fn shell_words(mut command: &str) -> Option<Vec<&str>> {
    let mut words = Vec::new();
    while !command.trim().is_empty() {
        let quoted = command.trim_start().starts_with(['\'', '"']);
        let (word, rest) = shell_word(command)?;
        if word.contains(['\'', '"', '$', '`', '|', '>', '<', '&', ';', '\n', '\r', '\0'])
            || (!quoted && word.contains(['(', ')', '{', '}', '#']))
        {
            return None;
        }
        words.push(word);
        command = rest;
    }
    Some(words)
}

fn encoding_assignment(statement: &str) -> bool {
    let Some((name, value)) = statement.trim().split_once('=') else {
        return false;
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "$env:pythonutf8" => matches!(value.trim(), "1" | "'1'" | "\"1\""),
        "$outputencoding" | "[console]::outputencoding" => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "[text.encoding]::utf8"
                | "[system.text.encoding]::utf8"
                | "[text.utf8encoding]::new()"
                | "[system.text.utf8encoding]::new()"
                | "[text.utf8encoding]::new($false)"
                | "[system.text.utf8encoding]::new($false)"
                | "new-object system.text.utf8encoding"
                | "new-object system.text.utf8encoding($false)"
                | "(new-object system.text.utf8encoding)"
                | "(new-object system.text.utf8encoding($false))"
        ),
        _ => false,
    }
}

fn read_statements(body: &str) -> impl Iterator<Item = &str> {
    body.split([';', '\n', '\r'])
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .skip_while(|statement| encoding_assignment(statement))
}

fn single_read_path(command: &str) -> Option<PathBuf> {
    let body = shell_body(command)?;
    let mut statements = read_statements(&body);
    let words = shell_words(statements.next()?)?;
    if statements.next().is_some() {
        return None;
    }
    let (verb, args) = words.split_first()?;
    let path = match verb.to_ascii_lowercase().as_str() {
        "cat" | "type" => {
            let [path] = args else { return None };
            path
        }
        "get-content" | "gc" => {
            let mut args = args.iter().copied();
            let mut path = None;
            while let Some(arg) = args.next() {
                match arg.to_ascii_lowercase().as_str() {
                    "-literalpath" | "-path" => {
                        if path.replace(args.next()?).is_some() {
                            return None;
                        }
                    }
                    "-raw" => {}
                    "-encoding" => {
                        if !args
                            .next()?
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                        {
                            return None;
                        }
                    }
                    "-erroraction" | "-ea" => {
                        if !matches!(
                            args.next()?.to_ascii_lowercase().as_str(),
                            "stop" | "continue" | "silentlycontinue" | "ignore" | "inquire"
                        ) {
                            return None;
                        }
                    }
                    "-totalcount" | "-head" | "-first" | "-tail" | "-last" | "-readcount" => {
                        if args.next()?.parse::<u64>().ok()? == 0 && !arg.eq_ignore_ascii_case("-readcount") {
                            return None;
                        }
                    }
                    _ if !arg.starts_with('-') && path.is_none() => path = Some(arg),
                    _ => return None,
                }
            }
            path?
        }
        _ => return None,
    };
    (!path.is_empty()
        && !path.starts_with('-')
        && !path.contains(['*', '?', '[', ']', ',', '%', '!', '~'])
        && (cfg!(windows) || !path.contains('\\')))
    .then(|| PathBuf::from(path))
}

fn structured_read_command(command: &str) -> bool {
    let Some(body) = shell_body(command) else { return false };
    let mut statements = body.split("&&").flat_map(read_statements).peekable();
    statements.peek().is_some()
        && statements.all(|statement| {
            let Some(words) = shell_words(statement) else {
                return false;
            };
            match words.as_slice() {
                ["sed", "-n", range, _] => range.strip_suffix('p').is_some_and(|range| {
                    !range.is_empty() && range.bytes().all(|byte| byte.is_ascii_digit() || byte == b',')
                }),
                ["head" | "tail" | "nl" | "wc", _, ..] | ["cat", "--", _] => true,
                _ => single_read_path(statement).is_some(),
            }
        })
}

fn push_unique_paths(dest: &mut Vec<PathBuf>, incoming: impl IntoIterator<Item = PathBuf>) {
    for path in incoming {
        if !path.as_os_str().is_empty() && !dest.contains(&path) {
            dest.push(path);
        }
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> String {
    if !input.as_bytes().contains(&b'%') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|err| String::from_utf8_lossy(&err.into_bytes()).into_owned())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\')
}

fn normalize_tool_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let decoded = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        let after_scheme = &trimmed[7..];
        let raw_url_path = if after_scheme
            .get(..9)
            .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
            && after_scheme[9..].starts_with('/')
        {
            &after_scheme[9..]
        } else {
            after_scheme
        };
        Some(percent_decode_utf8(raw_url_path))
    } else {
        None
    };
    let candidate = decoded.as_deref().unwrap_or(trimmed);
    let stripped_slashes = candidate.trim_start_matches('/');
    let normalized = if stripped_slashes.len() != candidate.len() && has_windows_drive_prefix(stripped_slashes) {
        stripped_slashes
    } else {
        candidate
    };
    PathBuf::from(normalized)
}

fn has_disqualifying_tool_fields(value: &Value) -> bool {
    has_disqualifying_fields(value, false)
}

fn has_disqualifying_fields(value: &Value, allow_command_field: bool) -> bool {
    const DISQUALIFYING_TOOL_KEYS: &[&str] = &[
        "Replacement",
        "Target",
        "Content",
        "Overwrite",
        "Append",
        "new_string",
        "old_string",
        "newString",
        "oldString",
        "newText",
        "oldText",
        "new_text",
        "old_text",
        "edits",
        "patch",
        "diff",
        "diffs",
        "Query",
        "query",
        "Pattern",
        "pattern",
        "CommandLine",
        "Command",
    ];
    let Some(obj) = value.as_object() else {
        return false;
    };
    (!allow_command_field && obj.contains_key("command"))
        || DISQUALIFYING_TOOL_KEYS.iter().any(|key| obj.contains_key(*key))
        || ["rawInput", "args"]
            .iter()
            .any(|nested| obj.get(*nested).is_some_and(has_disqualifying_tool_fields))
}

fn is_disqualifying_tool_name(name: &str) -> bool {
    let trimmed = name.trim().to_ascii_lowercase();
    let stripped = trimmed.strip_prefix("run ").map(str::trim_start).unwrap_or(&trimmed);
    let head = stripped
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ':'))
        .next()
        .unwrap_or_default();
    matches!(
        head,
        "edit_file"
            | "write_file"
            | "delete_file"
            | "move_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "run_command"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
    )
}

fn is_agy_file_title(name: &str) -> bool {
    let trimmed = name.trim();
    if !trimmed.get(..4).is_some_and(|head| head.eq_ignore_ascii_case("file")) {
        return false;
    }
    let rest = &trimmed[4..];
    if !rest.starts_with(':') && !rest.starts_with(|ch: char| ch.is_ascii_whitespace()) {
        return false;
    }
    !rest
        .trim_start_matches(|ch: char| ch == ':' || ch.is_ascii_whitespace())
        .is_empty()
}

fn tool_paths(value: &Value) -> Vec<PathBuf> {
    const FILE_KEYS: &[&str] = &[
        "path",
        "Path",
        "file",
        "File",
        "file_path",
        "filePath",
        "FilePath",
        "AbsolutePath",
        "absolute_path",
        "target_file",
        "targetFile",
        "TargetFile",
    ];
    let mut out = Vec::new();
    push_unique_paths(
        &mut out,
        FILE_KEYS
            .iter()
            .filter_map(|key| value.get(*key)?.as_str())
            .map(normalize_tool_path),
    );
    if let Some(obj) = value.as_object() {
        for nested in ["rawInput", "args"] {
            if let Some(inner) = obj.get(nested) {
                push_unique_paths(&mut out, tool_paths(inner));
            }
        }
    }
    out
}

fn is_read_tool(name: &str) -> bool {
    let trimmed = name.trim().to_ascii_lowercase();
    let stripped = trimmed.strip_prefix("run ").map(str::trim_start).unwrap_or(&trimmed);
    let head = stripped
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ':'))
        .next()
        .unwrap_or_default();
    if matches!(
        head,
        "read_file" | "read_text_file" | "readfile" | "view_file" | "viewfile"
    ) {
        return true;
    }
    if stripped != trimmed {
        return false;
    }
    if matches!(head, "read" | "reading" | "view" | "viewing") {
        let rest = trimmed[head.len()..].trim_start_matches([':', ' ']);
        let second = rest
            .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ':' | '/' | '\\'))
            .next()
            .unwrap_or_default();
        return !matches!(second, "url" | "terminal" | "resource" | "board" | "resources");
    }
    false
}

#[cfg(test)]
mod read_tool_tests {
    use super::*;
    use aionui_ai_agent::protocol::events::{
        AcpToolCallEventData, AcpToolCallLocationItem, AcpToolCallSessionUpdateKind, AcpToolCallUpdateData,
        StartEventData, TextEventData, ThinkingEventData, ToolCallEventData,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempWorkspaceDir(PathBuf);

    impl TempWorkspaceDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("aioncore-handoff-probe-{label}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp workspace");
            Self(dir)
        }
    }

    impl Drop for TempWorkspaceDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn command_frame(args: Value, status: ToolCallStatus) -> AgentStreamEvent {
        AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "codex_command_1".into(),
            name: "Run command".into(),
            args,
            status,
            input: None,
            output: None,
            description: None,
            parent_call_id: None,
        })
    }

    fn started_evidence<'a>(file: &'a VerifiedHandoffFile, workspace: &'a str) -> HandoffEvidence<'a> {
        let mut evidence = HandoffEvidence::new(file, workspace);
        evidence.observe(&AgentStreamEvent::Start(StartEventData::default()));
        evidence
    }

    #[test]
    fn powershell_single_file_read_accepts_only_allowed_error_actions() {
        for verb in ["Get-Content", "gc"] {
            for option in ["-ErrorAction", "-EA"] {
                for action in ["Stop", "Continue", "SilentlyContinue", "Ignore", "InQuIrE"] {
                    let command = format!("{verb} -LiteralPath 'handoff.md' {option} {action}");
                    assert_eq!(
                        single_read_path(&command),
                        Some(PathBuf::from("handoff.md")),
                        "{command}"
                    );
                }
                for action in [
                    "",
                    "Suspend",
                    "Break",
                    "Stop | Out-File other.md",
                    "Stop > other.md",
                    "Stop; Get-Content other.md",
                ] {
                    let command = format!("{verb} -LiteralPath 'handoff.md' {option} {action}");
                    assert_eq!(single_read_path(&command), None, "{command}");
                }
            }
        }
    }

    #[test]
    fn codex_command_reads_require_a_successful_read_of_the_current_file() {
        let workspace = TempWorkspaceDir::new("codex");
        let dir = workspace.0.join("notes");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("交接 文件.md");
        std::fs::write(&path, "handoff details").unwrap();
        let file = verify_handoff_file(&path, HandoffPathScope::ConversationWorkspace(&workspace.0)).unwrap();
        let ws = workspace.0.to_str().unwrap();
        let read = "Get-Content -LiteralPath '交接 文件.md' -Raw -Encoding UTF8";
        let powershell = |inner: &str| {
            json!({
                "type": "commandExecution",
                "cwd": dir,
                "command": format!(r#""C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe" -Command "{inner}""#),
                "commandActions": [{"type": "unknown", "command": inner}],
            })
        };
        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(powershell(read), ToolCallStatus::Running));
        evidence.observe(&command_frame(Value::Null, ToolCallStatus::Completed));
        assert_eq!(evidence.finish(), HandoffFinish::Read);

        for mut payload in [
            powershell(&format!(
                "$env:PYTHONUTF8 = '1'; [Console]::OutputEncoding = [Text.Encoding]::UTF8\n{read}"
            )),
            json!({"type":"commandExecution", "cwd":dir, "command":"pwsh -NoProfile -Command \"gc -LiteralPath '交接 文件.md' -Tail 2\""}),
            json!({"type":"commandExecution", "cwd":dir, "command":r#"pwsh -Command "gc -LiteralPath \"交接 文件.md\"""#}),
            json!({"type":"commandExecution", "command":"cat 'notes/交接 文件.md'"}),
            json!({"type":"commandExecution", "cwd":dir, "commandActions":[{"type":"unknown", "command":"type \"交接 文件.md\""}]}),
        ] {
            payload["exitCode"] = json!(0);
            let mut evidence = started_evidence(&file, ws);
            let AgentStreamEvent::ToolCall(mut frame) = command_frame(Value::Null, ToolCallStatus::Completed) else {
                unreachable!();
            };
            frame.input = Some(payload);
            evidence.observe(&AgentStreamEvent::ToolCall(frame));
            assert_eq!(evidence.finish(), HandoffFinish::Read);
        }

        let mut structured = json!({
            "type": "commandExecution",
            "cwd": dir,
            "command": "sed -n '1,8p' '交接 文件.md'",
            "commandActions": [{"type":"read", "path":"交接 文件.md", "command":"sed -n '1,8p' '交接 文件.md'"}],
            "exitCode": 0,
        });
        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(structured.clone(), ToolCallStatus::Completed));
        assert_eq!(evidence.finish(), HandoffFinish::Read);

        let mut mixed = structured.clone();
        mixed["commandActions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "listFiles", "path": "."}));
        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(mixed, ToolCallStatus::Completed));
        assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed);

        for script in [
            format!("{read} > other.md"),
            format!("{read} | Set-Content other.md"),
            format!("{read} | Out-File other.md"),
            format!("{read}; Remove-Item other.md"),
            format!("{read} -Wait"),
            format!("{read} &"),
            format!("$OutputEncoding = $(Write-Output UTF8); {read}"),
            "cat '交接 文件.md' other.md".into(),
            "Get-Content -LiteralPath '交接 文件.md' -TotalCount 0".into(),
        ] {
            let mut evidence = started_evidence(&file, ws);
            evidence.observe(&command_frame(powershell(&script), ToolCallStatus::Running));
            evidence.observe(&command_frame(powershell(read), ToolCallStatus::Completed));
            assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed, "{script}");
        }

        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(powershell(read), ToolCallStatus::Running));
        evidence.observe(&command_frame(
            json!({"type": "commandExecution", "exitCode": 1}),
            ToolCallStatus::Completed,
        ));
        assert_eq!(evidence.finish(), HandoffFinish::Failed(READ_FAILED));

        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(powershell(read), ToolCallStatus::Error));
        assert_eq!(evidence.finish(), HandoffFinish::Failed(READ_FAILED));

        structured["command"] = json!("sed -n '1,8p' '交接 文件.md' > other.md");
        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(structured, ToolCallStatus::Completed));
        assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed);

        let mut evidence = started_evidence(&file, ws);
        evidence.observe(&command_frame(powershell(read), ToolCallStatus::Running));
        std::fs::write(&path, "updated handoff details").unwrap();
        evidence.observe(&command_frame(Value::Null, ToolCallStatus::Completed));
        assert_eq!(evidence.finish(), HandoffFinish::Failed(FILE_CHANGED));
    }

    #[test]
    fn confirmation_survives_every_segment_boundary_and_large_utf8_summary() {
        let workspace = TempWorkspaceDir::new("response");
        let path = workspace.0.join("handoff.md");
        std::fs::write(
            &path,
            "标准轴 1 项、规格轴 4 项，共 5 项阻断。两项 05 接线核验单独交接。",
        )
        .unwrap();
        let file = verify_handoff_file(&path, HandoffPathScope::ConversationWorkspace(&workspace.0)).unwrap();
        let ws = workspace.0.to_str().unwrap();
        for boundary in [
            AgentStreamEvent::SegmentBreak,
            command_frame(Value::Null, ToolCallStatus::Running),
            AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
                session_id: "session".into(),
                update: AcpToolCallUpdateData {
                    started_at: None,
                    completed_at: None,
                    session_update: AcpToolCallSessionUpdateKind::ToolCall,
                    tool_call_id: "acp-call".into(),
                    status: Some(AcpToolCallStatus::InProgress),
                    title: None,
                    kind: None,
                    raw_input: None,
                    raw_output: None,
                    content: None,
                    locations: None,
                },
                meta: None,
            }),
            AgentStreamEvent::ToolGroup(vec![]),
            AgentStreamEvent::Thinking(ThinkingEventData {
                content: "Thinking".into(),
                subject: None,
                duration: None,
                status: None,
            }),
        ] {
            let mut evidence = started_evidence(&file, ws);
            evidence.confirmation = handoff_confirmation(&file);
            evidence.observe(&AgentStreamEvent::Text(TextEventData {
                content: "我会只读核对交接文件的末行，并查看团队收件箱是否有后续指派。".into(),
            }));
            evidence.observe(&boundary);
            let line = json!(file.content_utf8).to_string();
            evidence.observe(&AgentStreamEvent::Text(TextEventData {
                content: format!("`HANDOFF_CONFIRMATION:  {line}`"),
            }));
            assert_eq!(evidence.finish(), HandoffFinish::Read);
        }

        let line = json!(file.content_utf8);
        let mut evidence = started_evidence(&file, ws);
        evidence.confirmation = handoff_confirmation(&file);
        evidence.observe(&AgentStreamEvent::Text(TextEventData {
            content: format!("{}\nHANDOFF_CONFIRMATION: {line}", "交接摘要".repeat(3600)),
        }));
        assert_eq!(evidence.finish(), HandoffFinish::Read);
        assert!(evidence.response.len() <= 32768);

        let mut evidence = started_evidence(&file, ws);
        evidence.confirmation = handoff_confirmation(&file);
        evidence.observe(&AgentStreamEvent::Text(TextEventData {
            content: format!("prefix{}HANDOFF_CONFIRMATION: {line}", " ".repeat(32768)),
        }));
        assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed);
    }

    #[test]
    fn confirmation_accepts_a_bom_encoded_document_title() {
        let workspace = TempWorkspaceDir::new("bom-confirmation");
        let path = workspace.0.join("handoff.md");
        let title = "# 12 月 11 日商品预审回执";
        let raw_title = format!("\u{feff}{title}");
        let document = format!("{raw_title}\r\n\r\n正文\r\n~~~\r\n");
        std::fs::write(&path, &document).unwrap();
        let file = verify_handoff_file(&path, HandoffPathScope::ConversationWorkspace(&workspace.0)).unwrap();
        for (reply, result) in [
            (title, HandoffFinish::Read),
            (raw_title.as_str(), HandoffFinish::Read),
            ("# 另一份交接", HandoffFinish::Unconfirmed),
        ] {
            let mut evidence = started_evidence(&file, workspace.0.to_str().unwrap());
            evidence.confirmation = handoff_confirmation(&file);
            evidence.observe(&AgentStreamEvent::Text(TextEventData {
                content: format!("HANDOFF_CONFIRMATION: {}", json!(reply)),
            }));
            assert_eq!(evidence.finish(), result);
        }
        std::fs::write(&path, document.trim_start_matches('\u{feff}')).unwrap();
        assert!(!file.is_unchanged());
    }

    #[test]
    fn confirmation_selects_a_bounded_content_line() {
        let workspace = TempWorkspaceDir::new("confirmation");
        let path = workspace.0.join("handoff.md");
        let long = "交接内容甲乙丙".repeat(22);
        let over_limit = "交接".repeat(350);
        for (content, expected) in [
            (format!("小标题\n{long}\n"), Some(long.as_str())),
            (format!("{long}\n短句"), Some(long.as_str())),
            (format!("{long}\n{over_limit}"), Some(long.as_str())),
            ("# Handoff\n---\n".into(), Some("# Handoff")),
            ("---\n交接编号\n```\n".into(), Some("交接编号")),
            ("# Handoff\nSECRET_TOKEN=42\n".into(), Some("SECRET_TOKEN=42")),
            (over_limit, None),
        ] {
            std::fs::write(&path, content).unwrap();
            let file = verify_handoff_file(&path, HandoffPathScope::ConversationWorkspace(&workspace.0)).unwrap();
            let proof = handoff_confirmation(&file);
            assert_eq!(proof.map(|proof| proof.line), expected);
            let mut evidence = started_evidence(&file, workspace.0.to_str().unwrap());
            evidence.confirmation = handoff_confirmation(&file);
            evidence.observe(&AgentStreamEvent::Text(TextEventData {
                content: "I read the handoff.".into(),
            }));
            assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed);
        }
    }

    fn to_slash_and_uri_locations(path: &Path) -> (String, String, String) {
        let clean = display_handoff_path(path);
        let forward = clean.to_string_lossy().replace('\\', "/");
        let leading_slash = if forward.starts_with('/') {
            forward.clone()
        } else {
            format!("/{forward}")
        };
        let encoded = leading_slash
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'-' | b'_' | b'.') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect::<String>();
        let file_uri = format!("file://{encoded}");
        (forward, leading_slash, file_uri)
    }

    #[test]
    fn read_tool_classifier_handles_windows_drive_titles_and_agy_variants() {
        for valid in [
            "read_file",
            "view_file",
            "read_text_file",
            "Run view_file",
            "Run read_file",
            r"Read L:\AionUi\tmp\handoffs\handoff.md",
            r"View L:\AionUi\tmp\handoffs\handoff.md",
            r"Read file: C:\work\handoff.md",
            "Reading file (handoff.md)",
        ] {
            assert!(is_read_tool(valid), "expected read tool: {valid}");
        }
        for valid_agy in [
            "File handoff-solo-47fdf503.md",
            "File: handoff-solo-47fdf503.md",
            "file L:/ExampleProject/projects/AIONUI修复/handoff.md",
        ] {
            assert!(is_agy_file_title(valid_agy), "expected AGY file title: {valid_agy}");
        }
        for invalid_agy in ["File", "File:", "File   ", "filesystem", "file_search"] {
            assert!(
                !is_agy_file_title(invalid_agy),
                "unexpected AGY file title: {invalid_agy}"
            );
        }
        for non_read in [
            "grep_search",
            "find_by_name",
            "list_dir",
            "read_url_content",
            "read_terminal",
            "read_board",
            "Read URL https://example.com",
            "Run grep_search",
            "write_file",
            "edit_file",
        ] {
            assert!(!is_read_tool(non_read), "expected non-read tool: {non_read}");
        }
        assert_eq!(
            tool_paths(&json!({"Path": r"/L:/work/handoff.md", "AbsolutePath": r"///C:\work\alt.md"})),
            vec![PathBuf::from("L:/work/handoff.md"), PathBuf::from(r"C:\work\alt.md")]
        );
        assert_eq!(
            normalize_tool_path("file:///L:/ExampleProject/projects/AIONUI%E4%BF%AE%E5%A4%8D/handoff.md"),
            PathBuf::from("L:/ExampleProject/projects/AIONUI修复/handoff.md")
        );
        assert_eq!(
            normalize_tool_path("file://localhost/C:/work/handoff%20doc.md"),
            PathBuf::from("C:/work/handoff doc.md")
        );
    }

    #[test]
    fn handoff_evidence_recognizes_agy_1_5_18_two_frame_and_single_frame_file_reads_with_chinese_paths() {
        let temp = TempWorkspaceDir::new("agy1518-read");
        let ws = temp.0.join("AIONUI修复").join("存量夹具").join("工作区");
        std::fs::create_dir_all(&ws).expect("create chinese workspace");
        let handoff_name = "handoff-solo-47fdf503.md";
        let handoff_file = ws.join(handoff_name);
        std::fs::write(&handoff_file, "# Handoff\nSECRET_TOKEN=PLATINUM-42\n").expect("write handoff");

        let verified = verify_handoff_file(Path::new(handoff_name), HandoffPathScope::ConversationWorkspace(&ws))
            .expect("verify handoff file");
        let ws_str = ws.to_string_lossy().into_owned();
        let (forward_path, leading_slash_loc, file_uri_loc) = to_slash_and_uri_locations(&handoff_file);

        // 1. Exact AGY 1.5.18 two-frame ToolCall sequence (Running with rawInput Path -> Completed with /Drive:/ locations)
        let mut two_frame = HandoffEvidence::new(&verified, &ws_str);
        two_frame.observe(&AgentStreamEvent::Start(StartEventData::default()));
        two_frame.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "call_275835372288600916".into(),
            name: format!("File {handoff_name}"),
            args: json!({ "Path": forward_path }),
            status: ToolCallStatus::Running,
            input: Some(json!({ "Path": forward_path })),
            output: None,
            description: None,
            parent_call_id: None,
        }));
        two_frame.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "call_275835372288600916".into(),
            name: String::new(),
            args: Value::Null,
            status: ToolCallStatus::Completed,
            input: Some(json!({ "locations": [leading_slash_loc] })),
            output: None,
            description: None,
            parent_call_id: None,
        }));
        assert_eq!(two_frame.finish(), HandoffFinish::Read);

        // 2. Folded single-frame ToolCall event (as persisted in SQLite) + merged locations/paths fallback
        let unrelated_loc = format!("{leading_slash_loc}.other");
        let mut single_frame = HandoffEvidence::new(&verified, &ws_str);
        single_frame.observe(&AgentStreamEvent::Start(StartEventData::default()));
        single_frame.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "call_single_folded".into(),
            name: format!("File {handoff_name}"),
            args: json!({ "Path": forward_path }),
            status: ToolCallStatus::Completed,
            input: Some(json!({
                "Path": forward_path,
                "locations": [unrelated_loc, leading_slash_loc],
            })),
            output: None,
            description: None,
            parent_call_id: None,
        }));
        assert_eq!(single_frame.finish(), HandoffFinish::Read);

        // 3. AcpToolCall two-frame sequence with File: title, AcpToolCallKind::Read, and file:// percent-encoded UTF-8 URI
        let mut acp_frames = HandoffEvidence::new(&verified, &ws_str);
        acp_frames.observe(&AgentStreamEvent::Start(StartEventData::default()));
        acp_frames.observe(&AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
            session_id: "sess-1".into(),
            update: AcpToolCallUpdateData {
                started_at: None,
                completed_at: None,
                session_update: AcpToolCallSessionUpdateKind::ToolCall,
                tool_call_id: "acp_call_1".into(),
                status: Some(AcpToolCallStatus::InProgress),
                title: Some(format!("File: {handoff_name}")),
                kind: Some(AcpToolCallKind::Read),
                raw_input: None,
                raw_output: None,
                content: None,
                locations: None,
            },
            meta: None,
        }));
        acp_frames.observe(&AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
            session_id: "sess-1".into(),
            update: AcpToolCallUpdateData {
                started_at: None,
                completed_at: None,
                session_update: AcpToolCallSessionUpdateKind::ToolCallUpdate,
                tool_call_id: "acp_call_1".into(),
                status: Some(AcpToolCallStatus::Completed),
                title: None,
                kind: None,
                raw_input: None,
                raw_output: None,
                content: None,
                locations: Some(vec![AcpToolCallLocationItem { path: file_uri_loc }]),
            },
            meta: None,
        }));
        assert_eq!(acp_frames.finish(), HandoffFinish::Read);
    }

    #[test]
    fn handoff_evidence_disqualifies_edit_and_write_calls_across_frames_even_with_file_title() {
        let temp = TempWorkspaceDir::new("agy1518-neg");
        let ws = temp.0.join("AIONUI修复").join("工作区");
        std::fs::create_dir_all(&ws).expect("create workspace");
        let handoff_name = "handoff.md";
        let handoff_file = ws.join(handoff_name);
        std::fs::write(&handoff_file, "# Handoff\nImmutable content\n").expect("write handoff");

        let verified = verify_handoff_file(Path::new(handoff_name), HandoffPathScope::ConversationWorkspace(&ws))
            .expect("verify handoff file");
        let ws_str = ws.to_string_lossy().into_owned();
        let (forward_path, leading_slash_loc, _) = to_slash_and_uri_locations(&handoff_file);

        // 1. Two-frame edit_file ("File handoff.md" with Replacement/Target in frame 1, empty args + locations in frame 2)
        for write_payload in [
            json!({ "Path": forward_path, "Target": "Immutable", "Replacement": "Immutable" }),
            json!({ "Path": forward_path, "Content": "# Handoff\nImmutable content\n", "Overwrite": true }),
        ] {
            let mut evidence = HandoffEvidence::new(&verified, &ws_str);
            evidence.observe(&AgentStreamEvent::Start(StartEventData::default()));
            evidence.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: "call_edit_1".into(),
                name: format!("File {handoff_name}"),
                args: write_payload.clone(),
                status: ToolCallStatus::Running,
                input: Some(write_payload),
                output: None,
                description: None,
                parent_call_id: None,
            }));
            evidence.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: "call_edit_1".into(),
                name: String::new(),
                args: Value::Null,
                status: ToolCallStatus::Completed,
                input: Some(json!({ "locations": [leading_slash_loc] })),
                output: None,
                description: None,
                parent_call_id: None,
            }));
            assert_eq!(evidence.finish(), HandoffFinish::Unconfirmed);
        }

        // 2. AcpToolCall with AcpToolCallKind::Edit in frame 1 and kind=None + locations in Completed frame 2
        let mut acp_edit = HandoffEvidence::new(&verified, &ws_str);
        acp_edit.observe(&AgentStreamEvent::Start(StartEventData::default()));
        acp_edit.observe(&AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
            session_id: "sess-neg".into(),
            update: AcpToolCallUpdateData {
                started_at: None,
                completed_at: None,
                session_update: AcpToolCallSessionUpdateKind::ToolCall,
                tool_call_id: "acp_edit_1".into(),
                status: Some(AcpToolCallStatus::InProgress),
                title: Some(format!("File {handoff_name}")),
                kind: Some(AcpToolCallKind::Edit),
                raw_input: Some(json!({ "Path": forward_path })),
                raw_output: None,
                content: None,
                locations: None,
            },
            meta: None,
        }));
        acp_edit.observe(&AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
            session_id: "sess-neg".into(),
            update: AcpToolCallUpdateData {
                started_at: None,
                completed_at: None,
                session_update: AcpToolCallSessionUpdateKind::ToolCallUpdate,
                tool_call_id: "acp_edit_1".into(),
                status: Some(AcpToolCallStatus::Completed),
                title: None,
                kind: None,
                raw_input: None,
                raw_output: None,
                content: None,
                locations: Some(vec![AcpToolCallLocationItem {
                    path: leading_slash_loc.clone(),
                }]),
            },
            meta: None,
        }));
        assert_eq!(acp_edit.finish(), HandoffFinish::Unconfirmed);

        // 3. Standalone Completed ToolCall with "File handoff.md" and ONLY locations (no FILE_KEYS path and no AcpToolCallKind::Read)
        let mut orphan_completed = HandoffEvidence::new(&verified, &ws_str);
        orphan_completed.observe(&AgentStreamEvent::Start(StartEventData::default()));
        orphan_completed.observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "orphan_1".into(),
            name: format!("File {handoff_name}"),
            args: Value::Null,
            status: ToolCallStatus::Completed,
            input: Some(json!({ "locations": [leading_slash_loc] })),
            output: None,
            description: None,
            parent_call_id: None,
        }));
        assert_eq!(orphan_completed.finish(), HandoffFinish::Unconfirmed);
    }
}
