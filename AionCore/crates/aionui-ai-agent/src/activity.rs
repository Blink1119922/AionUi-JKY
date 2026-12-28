//! Per-prompt protocol facts. Timeout policy belongs to conversation.
use aionui_api_types::TeamToolName;
use aionui_session::SessionEvent;
use std::collections::{HashMap, HashSet};
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct TurnActivity {
    pub last_event_at: Instant,
    pub last_event: &'static str,
    pub tool_count: usize,
    pub tool_name: Option<String>,
    pub oldest_tool_at: Option<Instant>,
    pub latest_external_tool_activity_at: Option<Instant>,
    pub open_tools: usize,
    pub waiting_user: bool,
    pub unanswered_prompts: usize,
}

struct Tool {
    name: String,
    start: Instant,
    external: bool,
    last_activity_at: Instant,
}

pub(crate) struct ActivityLedger {
    last: Instant,
    event: &'static str,
    tools: HashMap<String, Tool>,
    completed: HashSet<String>,
    requests: HashSet<(bool, String)>,
}

impl Default for ActivityLedger {
    fn default() -> Self {
        Self {
            last: Instant::now(),
            event: "send",
            tools: Default::default(),
            completed: Default::default(),
            requests: Default::default(),
        }
    }
}

// A title can be a command line or a path. Keep only an identifier, never the arguments.
fn tool_name(title: &str) -> (String, bool) {
    fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
        let (head, rest) = text.split_once(char::is_whitespace)?;
        head.eq_ignore_ascii_case(word).then(|| rest.trim_start())
    }
    let title = title.trim();
    let title = strip_word(title, "run").unwrap_or(title);
    let mcp = strip_word(title, "mcp").and_then(|s| strip_word(s, "tool"));
    let title = mcp.unwrap_or(title);
    let token = |s: &str| s.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(s.len());
    let head = &title[..token(title)];
    let safe = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    // Ordinary labels can contain private arguments after a colon. A slash
    // outside a known server or MCP title may be part of a path.
    let id = if let Some((server, _)) = head.split_once([':', '/']) {
        if !safe(server) {
            return ("tool".into(), true);
        }
        if mcp.is_none() && !matches!(server, "aionui-team" | "aionui_team") {
            if head[server.len()..].starts_with(':') && !title[server.len() + 1..].starts_with(['/', '\\']) {
                return (server.chars().take(80).collect(), true);
            }
            return ("tool".into(), true);
        }
        let rest = title[server.len() + 1..].trim_start();
        &rest[..token(rest)]
    } else {
        head
    };
    let id = id
        .strip_prefix("mcp_aionui-team_")
        .or_else(|| id.strip_prefix("mcp_aionui_team_"))
        .unwrap_or(id);
    let mut parts = id.rsplit('.').flat_map(|s| s.rsplit("__"));
    let name = parts.next().unwrap_or_default();
    if !safe(name) || !parts.all(safe) {
        return ("tool".into(), true);
    }
    (name.chars().take(80).collect(), TeamToolName::parse(name).is_none())
}

impl ActivityLedger {
    pub(crate) fn observe(&mut self, event: &SessionEvent) {
        use SessionEvent::*;
        let now = Instant::now();
        self.event = match event {
            MessageDelta { text, .. } | ThoughtDelta { text, .. } if !text.is_empty() => {
                if matches!(event, MessageDelta { .. }) {
                    "text"
                } else {
                    "thought"
                }
            }
            ToolCall { tool_use_id, name, .. } if !tool_use_id.is_empty() && !self.completed.contains(tool_use_id) => {
                self.tools
                    .entry(tool_use_id.clone())
                    .or_insert_with(|| {
                        let (name, external) = tool_name(name);
                        Tool {
                            name,
                            external,
                            start: now,
                            last_activity_at: now,
                        }
                    })
                    .last_activity_at = now;
                "tool_call"
            }
            ToolProgress { tool_use_id }
            | ToolOutputDelta {
                item_id: tool_use_id, ..
            } => {
                let Some(tool) = self.tools.get_mut(tool_use_id) else {
                    return;
                };
                tool.last_activity_at = now;
                "tool_progress"
            }
            ToolResult { tool_use_id, .. } if !tool_use_id.is_empty() => {
                self.completed.insert(tool_use_id.clone());
                self.tools.remove(tool_use_id);
                "tool_result"
            }
            Plan { .. } => "plan",
            UsageDelta { .. } => "usage",
            Permission { request_id, .. } | Ask { request_id, .. } => {
                self.requests.insert((matches!(event, Ask { .. }), request_id.clone()));
                "request"
            }
            PermissionResolved { request_id, .. } | AskResolved { request_id } => {
                self.requests
                    .remove(&(matches!(event, AskResolved { .. }), request_id.clone()));
                "answer"
            }
            PromptAccepted { .. }
            | MessageLifecycle {
                phase: aionui_session::MessageLifecyclePhase::Completed,
                ..
            } => "prompt",
            _ => return,
        };
        self.last = now;
    }

    pub(crate) fn snapshot(&self, unanswered_prompts: usize) -> TurnActivity {
        let live = self.tools.values().filter(|t| t.external);
        let tool_count = live.clone().count();
        let latest_external_tool_activity_at = live.clone().map(|t| t.last_activity_at).max();
        let oldest = live.min_by_key(|t| t.start);
        TurnActivity {
            last_event_at: self.last,
            last_event: self.event,
            tool_count,
            tool_name: oldest.map(|t| t.name.clone()),
            oldest_tool_at: oldest.map(|t| t.start),
            latest_external_tool_activity_at,
            open_tools: self.tools.len(),
            waiting_user: !self.requests.is_empty(),
            unanswered_prompts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waiting_for_independent_questions_and_permissions_ends_only_after_both_answers() {
        use aionui_session::PermissionKind;
        let mut ledger = ActivityLedger::default();
        ledger.observe(&SessionEvent::Ask {
            request_id: "a".into(),
            questions: serde_json::Value::Null,
        });
        ledger.observe(&SessionEvent::Permission {
            request_id: "a".into(),
            kind: PermissionKind::Tool,
            metadata: None,
            tool_name: None,
            input: None,
        });
        assert!(ledger.snapshot(1).waiting_user);
        ledger.observe(&SessionEvent::AskResolved { request_id: "a".into() });
        assert!(ledger.snapshot(1).waiting_user);
        ledger.observe(&SessionEvent::PermissionResolved {
            request_id: "a".into(),
            kind: PermissionKind::Tool,
        });
        assert!(!ledger.snapshot(1).waiting_user);
    }

    #[test]
    fn names_hide_arguments_paths_and_recognize_prefixed_team_tools() {
        for (title, expected) in [
            ("Run team_task_create", "team_task_create"),
            ("Run team_task_update", "team_task_update"),
            ("MCP Tool team_task_create", "team_task_create"),
            ("aionui-team/team_task_update", "team_task_update"),
            ("aionui-team: team_task_update", "team_task_update"),
            ("mcp_aionui-team_team_task_update", "team_task_update"),
            ("mcp_aionui_team_team_task_update", "team_task_update"),
            ("rUn McP tOoL mcp__aionui-team__team_task_update", "team_task_update"),
        ] {
            assert_eq!(tool_name(title), (expected.into(), false), "{title}");
        }
        for (title, expected) in [
            ("File: handoff.md", "File"),
            ("Search: secret", "Search"),
            ("Run manage_task", "manage_task"),
            ("Run shell /secret/path", "shell"),
            ("MCP Tool example: read(secret)", "read"),
            ("Run /secret/path", "tool"),
            ("Run /secret/path.txt", "tool"),
            ("Run C:\\ExampleWorkspace\\path", "tool"),
        ] {
            assert_eq!(tool_name(title), (expected.into(), true), "{title}");
        }
        for name in [
            "team_members",
            "mcp__aionui_team__team_members",
            "aionui_team.team_members",
            "mcp_aionui_team_team_members",
        ] {
            assert_eq!(tool_name(name), ("team_members".into(), false));
        }
        assert_eq!(tool_name("/home/private/file"), ("tool".into(), true));
        assert_eq!(tool_name("read(secret)"), ("read".into(), true));
        assert_eq!(tool_name(&"a".repeat(100)).0.len(), 80);
    }

    #[test]
    fn external_tools_survive_model_output_until_result() {
        let mut ledger = ActivityLedger::default();
        let tool = |id: &str, name: &str| SessionEvent::ToolCall {
            tool_use_id: id.into(),
            name: name.into(),
            subagent: aionui_session::SubagentKind::Inline,
            input: serde_json::json!({"secret":"never"}),
            parent_tool_use_id: None,
        };
        ledger.observe(&tool("1", "shell /private/path"));
        let first = ledger.snapshot(1);
        assert_eq!(first.tool_name.as_deref(), Some("shell"));
        ledger.observe(&tool("1", "shell"));
        let repeated = ledger.snapshot(1).last_event_at;
        ledger.observe(&tool("2", "mcp__aionui_team__team_task_create"));
        assert_eq!(ledger.snapshot(1).tool_count, 1);
        assert_eq!(ledger.snapshot(1).oldest_tool_at, first.oldest_tool_at);
        ledger.observe(&SessionEvent::ThoughtDelta {
            item_id: "t".into(),
            text: "next".into(),
        });
        assert_eq!(ledger.snapshot(1).tool_count, 1);
        ledger.observe(&SessionEvent::MessageDelta {
            item_id: "m".into(),
            text: "still waiting".into(),
        });
        assert_eq!(ledger.snapshot(1).tool_count, 1);
        ledger.observe(&SessionEvent::UsageDelta {
            input_tokens: 1,
            output_tokens: 1,
            total_tokens: 2,
            cost_usd: None,
            breakdown: Default::default(),
            context_window: None,
        });
        let active = ledger.snapshot(1);
        assert_eq!(active.latest_external_tool_activity_at, Some(repeated));
        assert_eq!(active.tool_count, 1);
        assert_eq!(active.oldest_tool_at, first.oldest_tool_at);
        assert_eq!(active.tool_name.as_deref(), Some("shell"));
        ledger.observe(&SessionEvent::ToolProgress {
            tool_use_id: "1".into(),
        });
        assert_eq!(ledger.snapshot(1).tool_count, 1);
        assert_eq!(
            ledger.snapshot(1).latest_external_tool_activity_at,
            Some(ledger.snapshot(1).last_event_at)
        );
        ledger.observe(&SessionEvent::ToolOutputDelta {
            item_id: "1".into(),
            text: "progress".into(),
        });
        assert_eq!(
            ledger.snapshot(1).latest_external_tool_activity_at,
            Some(ledger.snapshot(1).last_event_at)
        );
        ledger.observe(&SessionEvent::ToolResult {
            tool_use_id: "1".into(),
            is_error: true,
            content: vec![],
            parent_tool_use_id: None,
        });
        assert_eq!(ledger.snapshot(1).tool_count, 0);
        assert_eq!(ledger.snapshot(1).open_tools, 1);
        assert!(ledger.snapshot(1).latest_external_tool_activity_at.is_none());
        // A repeated start after a terminal frame cannot resurrect this id.
        ledger.observe(&tool("1", "shell"));
        assert_eq!(ledger.snapshot(1).tool_count, 0);
        let last = ledger.snapshot(1).last_event_at;
        ledger.observe(&SessionEvent::Heartbeat);
        assert_eq!(ledger.snapshot(1).last_event_at, last);
    }
}
