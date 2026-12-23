use crate::types::{ContextGovernanceState, TaskStatus, TeamAgent, TeamTask, TeammateRole, TeammateStatus};

/// Emergency escape-hatch environment variable that bypasses module-completion
/// lock interception when set to `"1"` or `"true"` (case-insensitive).
/// Governance state fields remain persisted and readable.
pub const DISABLE_MODULE_COMPLETION_LOCK_ENV: &str = "AIONUI_DISABLE_MODULE_COMPLETION_LOCK";

/// Stable machine-readable error code attached to module-completion lock
/// rejections on tool calls.
pub const MODULE_COMPLETION_LOCKED_ERROR_CODE: &str = "TEAM_MODULE_COMPLETION_LOCKED";

/// Compaction threshold at which a member enters yellow-light status and a
/// teammate receives a one-time wrap-up reminder (no red-light hard blocking).
pub const YELLOW_COMPACTION_THRESHOLD: u64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum YellowCompactionReminder {
    Teammate(u64),
    Deputy(u64),
}

pub(crate) fn deputy_yellow_level(count: u64) -> Option<u8> {
    match count {
        ..YELLOW_COMPACTION_THRESHOLD => None,
        YELLOW_COMPACTION_THRESHOLD => Some(1),
        _ => Some(2),
    }
}

pub(crate) fn claim_yellow_reminder(
    role: TeammateRole,
    deputy: bool,
    gov: &mut ContextGovernanceState,
) -> Option<YellowCompactionReminder> {
    if role != TeammateRole::Teammate {
        return None;
    }
    let count = gov.compaction_count;
    if deputy {
        let level = deputy_yellow_level(count)?;
        if gov.deputy_yellow_reminded_level.unwrap_or(0) < level {
            gov.deputy_yellow_reminded_level = Some(level);
            return Some(YellowCompactionReminder::Deputy(count));
        }
    } else if count >= YELLOW_COMPACTION_THRESHOLD && gov.yellow_reminded_epoch != Some(gov.context_reset_epoch) {
        gov.yellow_reminded_epoch = Some(gov.context_reset_epoch);
        return Some(YellowCompactionReminder::Teammate(count));
    }
    None
}

/// Returns `true` when `AIONUI_DISABLE_MODULE_COMPLETION_LOCK` is `"1"` or
/// `"true"` (case-insensitive, surrounding whitespace ignored).
pub fn is_module_completion_lock_disabled() -> bool {
    is_disable_env_value(std::env::var(DISABLE_MODULE_COMPLETION_LOCK_ENV).ok().as_deref())
}

pub(crate) fn is_disable_env_value(value: Option<&str>) -> bool {
    value
        .map(|raw| raw.trim().to_ascii_lowercase())
        .is_some_and(|normalized| normalized == "1" || normalized == "true")
}

/// Parses the single-turn `[fix]` bypass prefix.
///
/// Trims outer whitespace, skips any number of leading `@<token>` mentions, and
/// matches a case-insensitive `[fix]` prefix followed by end-of-string,
/// whitespace, colon (`:` / `：`), or punctuation.
pub fn has_fix_prefix(text: &str) -> bool {
    let mut rest = text.trim();
    while let Some(after_at) = rest.strip_prefix('@') {
        let token_len = after_at.find(char::is_whitespace).unwrap_or(after_at.len());
        if token_len == 0 {
            break;
        }
        rest = after_at[token_len..].trim_start();
    }
    let Some(prefix) = rest.get(..5) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("[fix]") {
        return false;
    }
    match rest[5..].chars().next() {
        None => true,
        Some(ch) => ch.is_whitespace() || is_fix_delimiter_punctuation(ch),
    }
}

fn is_fix_delimiter_punctuation(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '：' | '，'
                | '。'
                | '、'
                | '；'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '—'
                | '–'
                | '·'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

/// Returns `true` if `slot_id` currently owns at least one `in_progress` task.
pub fn has_in_progress_task(tasks: &[TeamTask], slot_id: &str) -> bool {
    tasks
        .iter()
        .any(|task| task.owner.as_deref() == Some(slot_id) && task.status == TaskStatus::InProgress)
}

/// Returns `true` when `agent` is a non-lead teammate currently gated by the
/// module completion lock (and the emergency disable switch is off).
///
/// The persisted `awaiting_context_reset` flag is the single source of truth:
/// - it is only armed when the teammate finishes their last `in_progress` task,
/// - a single-turn `[fix]` task update must NOT silently unlock subsequent
///   normal dispatches merely by putting a task into `in_progress`,
/// - only an explicit context reset or a Lead reopen of the completed module
///   task clears `awaiting_context_reset`.
pub fn is_teammate_locked_for_dispatch(agent: &TeamAgent) -> bool {
    !is_module_completion_lock_disabled()
        && agent.role == TeammateRole::Teammate
        && !agent.deputy
        && agent.context_governance.awaiting_context_reset
}

/// Returns `true` when a deferred downstream task is still owned by `slot_id`,
/// non-terminal, and has no remaining blockers.
pub fn is_task_eligible_for_deferred_wake(task: &TeamTask, slot_id: &str) -> bool {
    task.owner.as_deref() == Some(slot_id)
        && !matches!(task.status, TaskStatus::Completed | TaskStatus::Deleted)
        && task.blocked_by.is_empty()
}

/// Renders the mailbox notice a task owner receives when a task becomes theirs
/// to act on. Shared by live assignment notifications and post-reset deferred
/// wake dispatches.
pub(crate) fn format_task_assignment_notice(task: &TeamTask) -> String {
    let mut notice = format!("📋 Task assigned to you (#{}): {}", task.id, task.subject);
    if let Some(desc) = task.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        notice.push_str("\n\n");
        notice.push_str(desc);
    }
    notice
}

/// Formats the Chinese rejection reason surfaced to the Lead when a single
/// teammate is blocked by the module completion lock.
pub fn format_module_completion_lock_error(agent: &TeamAgent) -> String {
    let subject = agent
        .context_governance
        .completed_module_subject
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("上一模块");
    let task_id = agent
        .context_governance
        .completed_module_task_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("unknown");
    format!(
        "【模块结单锁】成员「{}」({}) 已完成上一模块任务「{}」({})，尚未重置上下文。开启新模块前请先确认成果已落盘，再调用 team_clear_agent_context(slot_id=\"{}\") 清空上下文；若仅需对当前模块顺手微调，请在消息开头加上 [fix] 后重发（切勿盲目重试）。",
        agent.name, agent.slot_id, subject, task_id, agent.slot_id
    )
}

/// Formats the Chinese rejection reason for a whole-broadcast (`to="*"`)
/// rejection listing every locked teammate (`name (slot_id)`).
pub fn format_broadcast_module_completion_lock_error(locked: &[&TeamAgent]) -> String {
    if let [single] = locked {
        let subject = single
            .context_governance
            .completed_module_subject
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("上一模块");
        let task_id = single
            .context_governance
            .completed_module_task_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("unknown");
        return format!(
            "【模块结单锁】整条广播已拒绝（未向任何成员发送）：成员「{}」({}) 已完成上一模块任务「{}」({})，尚未重置上下文。开启新模块前请先确认成果已落盘，再调用 team_clear_agent_context(slot_id=\"{}\") 清空上下文；若仅需对当前模块顺手微调，请在消息开头加上 [fix] 后重发（切勿盲目重试）。",
            single.name, single.slot_id, subject, task_id, single.slot_id
        );
    }

    let members = locked
        .iter()
        .map(|agent| format!("{} ({})", agent.name, agent.slot_id))
        .collect::<Vec<_>>()
        .join("、");
    format!(
        "【模块结单锁】整条广播已拒绝（未向任何成员发送）：以下成员已完成上一模块任务且尚未重置上下文：{members}。开启新模块前请先确认成果已落盘，再分别为其调用 team_clear_agent_context 清空上下文；若仅需对当前模块顺手微调，请在消息开头加上 [fix] 后重发（切勿盲目重试）。"
    )
}

/// Formats the system notice written to the Lead's mailbox when a downstream
/// task is unblocked while its teammate owner is awaiting a context reset.
pub fn format_deferred_wake_leader_notice(task: &TeamTask, owner: &TeamAgent) -> String {
    format!(
        "【模块结单锁】下游任务 #{}「{}」已解除阻塞，但负责人「{}」({}) 刚完成上一模块尚未重置上下文，已暂缓唤醒其旧上下文。请先确认上一模块成果已落盘，再调用 team_clear_agent_context(slot_id=\"{}\") 清空上下文，重置完成后将自动补发该任务唤醒。",
        task.id, task.subject, owner.name, owner.slot_id, owner.slot_id
    )
}

pub(crate) fn format_deputy_yellow_compaction_reminder(count: u64) -> String {
    let urgency = if count > YELLOW_COMPACTION_THRESHOLD {
        "（升级提醒）"
    } else {
        ""
    };
    format!(
        "【副队长上下文黄灯提醒】已压缩 {count} 次{urgency}。副队长豁免模块结单自动换新，且不可自行清理上下文。请在当前波次收口安全点落盘 handoff.md，向主队长发送 [milestone] 汇报，另起一行写 [handoff] <path.md>，请求主队长调用 team_clear_agent_context。"
    )
}

pub(crate) fn format_deputy_yellow_alert(deputy: &TeamAgent) -> String {
    let gov = &deputy.context_governance;
    let path = gov.deputy_yellow_handoff_path.as_deref().unwrap_or("尚无可读候选");
    format!(
        "【副队长上下文黄灯告警】{}（slot_id={}）已压缩 {} 次，当前状态 {}，候选交接路径 {}。请核对交接文件，确认副队长空闲且无在途工作，再调用 team_clear_agent_context(slot_id, handoff_path)，成功后发送续办消息。",
        deputy.name,
        deputy.slot_id,
        gov.compaction_count,
        deputy.status.unwrap_or(TeammateStatus::Idle),
        path,
    )
}

/// Formats the one-time Chinese yellow-light wrap-up reminder appended to a
/// teammate's wake payload once `compaction_count >= YELLOW_COMPACTION_THRESHOLD`.
pub fn format_yellow_compaction_reminder(count: u64) -> String {
    format!(
        "【上下文黄灯收尾提醒】你当前上下文已累计触发 {count} 次自动压缩（达到黄灯水位 2 次）。请聚焦完成当前模块并落盘成果。任务标为 completed 且本轮结束后，系统会在安全点自动切换新上下文。如需交接文档，请在汇报中单独一行写 [handoff] <path.md> 或 handoff_path: <path.md>。后续 [fix] 小修以已落盘成果和可选交接文档为依据。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ContextGovernanceState;

    fn sample_agent(slot_id: &str, name: &str, role: TeammateRole, locked: bool) -> TeamAgent {
        TeamAgent {
            slot_id: slot_id.into(),
            name: name.into(),
            role,
            deputy: false,
            conversation_id: format!("conv-{slot_id}"),
            backend: "claude".into(),
            model: "sonnet".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: ContextGovernanceState {
                awaiting_context_reset: locked,
                completed_module_task_id: locked.then(|| "tk-1".into()),
                completed_module_subject: locked.then(|| "Module A".into()),
                ..Default::default()
            },
        }
    }

    fn sample_task(id: &str, owner: Option<&str>, status: TaskStatus, blocked_by: Vec<String>) -> TeamTask {
        TeamTask {
            id: id.into(),
            team_id: "team-1".into(),
            subject: format!("Task {id}"),
            description: None,
            status,
            owner: owner.map(str::to_owned),
            blocked_by,
            blocks: vec![],
            metadata: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn fix_prefix_accepts_case_insensitive_mentions_and_delimiters() {
        for accepted in [
            "[fix]",
            "  [fix]  ",
            "[FIX] patch typo",
            "[Fix]: add null guard",
            "[fix]：顺手补一个断言",
            "[fix], tweak message",
            "@worker [fix] adjust log",
            "@worker-1 @worker-2 [FIX]：加一行日志",
            "@小明 [fix] 顺手修一下",
            "\t@worker-a\n  [FiX]!",
        ] {
            assert!(has_fix_prefix(accepted), "expected accepted: {accepted:?}");
        }
    }

    #[test]
    fn fix_prefix_rejects_non_prefix_and_glued_words() {
        for rejected in [
            "",
            "   ",
            "please [fix] this",
            "[fixed] typo",
            "[fix]typo",
            "[fix]修复",
            "[fix]123",
            "@ [fix] invalid empty mention",
            "fix: without brackets",
            "@worker hello [fix]",
        ] {
            assert!(!has_fix_prefix(rejected), "expected rejected: {rejected:?}");
        }
    }

    #[test]
    fn disable_env_value_parses_truthy_flags_only() {
        assert!(is_disable_env_value(Some("1")));
        assert!(is_disable_env_value(Some("true")));
        assert!(is_disable_env_value(Some("TRUE")));
        assert!(is_disable_env_value(Some("  True  ")));
        assert!(!is_disable_env_value(Some("0")));
        assert!(!is_disable_env_value(Some("false")));
        assert!(!is_disable_env_value(Some("")));
        assert!(!is_disable_env_value(None));
    }

    #[test]
    fn teammate_lock_respects_role_and_persisted_flag_even_with_fix_in_progress_task() {
        let locked_worker = sample_agent("w1", "Worker", TeammateRole::Teammate, true);
        let locked_lead = sample_agent("lead", "Lead", TeammateRole::Lead, true);
        let unlocked_worker = sample_agent("w2", "Worker2", TeammateRole::Teammate, false);

        assert!(is_teammate_locked_for_dispatch(&locked_worker));
        assert!(!is_teammate_locked_for_dispatch(&locked_lead));
        assert!(!is_teammate_locked_for_dispatch(&unlocked_worker));

        let with_in_progress = vec![sample_task("t2", Some("w1"), TaskStatus::InProgress, vec![])];
        assert!(has_in_progress_task(&with_in_progress, "w1"));
        assert!(
            is_teammate_locked_for_dispatch(&locked_worker),
            "a [fix]-bypassed in_progress task must not disable the persisted completion lock"
        );
    }

    #[test]
    fn rejection_templates_include_required_chinese_guidance() {
        let w1 = sample_agent("w1", "Backend", TeammateRole::Teammate, true);
        let single = format_module_completion_lock_error(&w1);
        assert!(single.contains("【模块结单锁】"));
        assert!(single.contains("Backend"));
        assert!(single.contains("w1"));
        assert!(single.contains("Module A"));
        assert!(single.contains("tk-1"));
        assert!(single.contains("team_clear_agent_context(slot_id=\"w1\")"));
        assert!(single.contains("[fix]"));

        let w2 = sample_agent("w2", "Frontend", TeammateRole::Teammate, true);
        let multi = format_broadcast_module_completion_lock_error(&[&w1, &w2]);
        assert!(multi.contains("【模块结单锁】"));
        assert!(multi.contains("Backend (w1)"));
        assert!(multi.contains("Frontend (w2)"));
        assert!(multi.contains("team_clear_agent_context"));
        assert!(multi.contains("[fix]"));
    }

    #[test]
    fn yellow_compaction_reminder_matches_required_chinese_guidance() {
        assert_eq!(YELLOW_COMPACTION_THRESHOLD, 2);
        let reminder = format_yellow_compaction_reminder(2);
        assert_eq!(
            reminder,
            "【上下文黄灯收尾提醒】你当前上下文已累计触发 2 次自动压缩（达到黄灯水位 2 次）。请聚焦完成当前模块并落盘成果。任务标为 completed 且本轮结束后，系统会在安全点自动切换新上下文。如需交接文档，请在汇报中单独一行写 [handoff] <path.md> 或 handoff_path: <path.md>。后续 [fix] 小修以已落盘成果和可选交接文档为依据。"
        );
    }
}
