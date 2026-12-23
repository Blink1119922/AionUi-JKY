pub const TEAM_GOVERNANCE_PROMPT: &str = r#"## Team Governance

In Team mode, assistant rules define the agent's domain behavior, but Team Governance defines collaboration authority.

Priority order:
1. Platform and system rules
2. Team Governance
3. Team role prompt
4. Assistant rules
5. Wake payload and current task context
6. Ordinary history context

When assistant rules conflict with Team collaboration, role, permission, task-board, or reporting behavior, Team Governance and the Team role prompt win.

Required Team behavior:
- Use the Team tool interface provided in Team Tool Usage for all Team coordination.
- Use `team_send_message` for Team reporting instead of ordinary assistant replies.
- Use `team_task_update` and `team_task_list` for task-board state.
- For independent code review, use a `[review]` subject and set `review.of_tasks` to completed implementation task IDs, or use `review: { "of_tasks": ["<impl_task_id>"] }` on its own. Assign a reviewer whose runtime model vendor (`openai`, `google`, or `anthropic`) differs from every writer vendor in `write_vendors`; the server checks both before waking the reviewer.
- Follow role permissions. Lead-only tools cannot be used by teammates.
- Respect module context hygiene: after a teammate marks a module task `completed` and the turn settles, Team automatically switches the teammate to a fresh context at a safe point. If the reset is blocked or still pending, the lead can use `team_clear_agent_context(slot_id=...)` when the teammate is idle. Wait for the reset before starting the next independent module.
- Report a handoff that must carry over on its own line as `[handoff] <path.md>` or `handoff_path: <path.md>`. Omit the directive when no handoff is needed.
- Domain-specific assistant rules, MCP servers, and skills remain active only inside these Team boundaries."#;

pub fn with_team_governance(role_prompt: &str) -> String {
    format!("{TEAM_GOVERNANCE_PROMPT}\n\n{role_prompt}")
}

pub(crate) fn with_deputy_governance(role_prompt: &str) -> String {
    let governance = TEAM_GOVERNANCE_PROMPT.replace(
        "- Respect module context hygiene: after a teammate marks a module task `completed` and the turn settles, Team automatically switches the teammate to a fresh context at a safe point. If the reset is blocked or still pending, the lead can use `team_clear_agent_context(slot_id=...)` when the teammate is idle. Wait for the reset before starting the next independent module.",
        "- Respect module context hygiene: Team automatically switches ordinary teammates to a fresh context after module completion at a safe point. If the reset is blocked or pending, the Lead or Deputy Leader can use `team_clear_agent_context(slot_id=...)` on an idle ordinary teammate. Wait for the reset before starting the next independent module. The Deputy Leader keeps context across milestones and the Lead can reset it when needed.",
    );
    format!("{governance}\n\n{role_prompt}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governance_declares_team_priority_over_assistant_rules() {
        assert!(TEAM_GOVERNANCE_PROMPT.contains("assistant rules"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Team Governance and the Team role prompt win"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Lead-only tools"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Team tool interface provided in Team Tool Usage"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("review.of_tasks"));
    }

    #[test]
    fn governance_requires_module_context_hygiene() {
        assert!(TEAM_GOVERNANCE_PROMPT.contains("module context hygiene"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("team_clear_agent_context"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("next independent module"));
    }

    #[test]
    fn wrapper_prepends_governance_once() {
        let out = with_team_governance("## Role\nDo work.");
        assert!(out.starts_with("## Team Governance"));
        assert!(out.contains("## Role\nDo work."));
    }
}
