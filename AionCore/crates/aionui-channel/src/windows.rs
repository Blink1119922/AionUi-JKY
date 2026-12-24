//! WeChat window decisions run after authorization, before any agent I/O.
use crate::{
    error::ChannelError,
    message_service::ChannelMessageService,
    session::SessionManager,
    types::{MessageContentType, PluginType, UnifiedIncomingMessage},
};
use aionui_db::models::AssistantSessionRow;

pub(crate) struct ChatWindows<'a> {
    pub sessions: &'a SessionManager,
    pub sender: &'a dyn crate::stream_relay::ChannelSender,
    pub messages: &'a ChannelMessageService,
}

#[derive(Debug, PartialEq)]
enum Choice<'a> {
    Help,
    Status,
    New(&'a str),
    Current(&'a str),
}

fn parse_command(text: &str, command: bool) -> Choice<'_> {
    if command && let Some(input) = text.trim_start().strip_prefix(['/', '／']) {
        let (word, body) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        match word.to_ascii_lowercase().as_str() {
            "new" | "clear" | "reset" => return Choice::New(body.trim_start()),
            "status" => return Choice::Status,
            "help" => return Choice::Help,
            _ => {}
        }
    }
    Choice::Current(text)
}

#[derive(Default, Copy, Clone)]
struct Activity<'a> {
    id: Option<&'a str>,
    last_reply: i64,
    latest_text: i64,
    busy: bool,
}

#[derive(Debug, PartialEq)]
enum Route<'a> {
    Stay,
    Ambiguous,
    Switch(&'a str),
    Protect(&'a str),
}

fn latest(records: &[crate::push::PushRecord], received_at: i64) -> Option<(&str, i64)> {
    records
        .iter()
        .filter_map(|r| Some((r.conversation_id.as_str(), r.complete_shown_at?)))
        .filter(|(_, at)| *at < received_at)
        .max_by_key(|(_, at)| *at)
}

// Explicit commands are resolved before reading the ledger.
fn choose<'a>(
    hits: &std::collections::HashSet<&'a str>,
    readable: bool,
    candidate: Option<(&'a str, i64)>,
    current: Activity<'_>,
    received_at: i64,
) -> Route<'a> {
    let candidate = candidate.filter(|(_, at)| *at > current.last_reply);
    let switch = |id| {
        if current.id == Some(id) {
            Route::Stay
        } else {
            Route::Switch(id)
        }
    };
    if hits.len() == 1 {
        return switch(hits.iter().next().unwrap());
    }
    if !hits.is_empty() {
        return candidate
            .filter(|(id, _)| hits.contains(id))
            .map_or(Route::Ambiguous, |(id, _)| switch(id));
    }
    let Some((id, shown)) = candidate else {
        return Route::Stay;
    };
    if readable || Some(id) == current.id {
        return Route::Stay;
    }
    let seen = current.last_reply.max(current.latest_text);
    if current.id.is_some() && (current.busy || shown <= seen || received_at.saturating_sub(seen) < 300_000) {
        Route::Protect(id)
    } else {
        Route::Switch(id)
    }
}

pub(crate) struct Plan {
    pub notice: Option<String>,
    pub send: Option<(AssistantSessionRow, String)>,
}

impl Plan {
    pub fn reply(text: impl Into<String>) -> Self {
        Self {
            notice: Some(text.into()),
            send: None,
        }
    }
}

impl ChatWindows<'_> {
    pub async fn resolve(&self, owner: &str, user: &str, msg: &UnifiedIncomingMessage) -> Result<Plan, ChannelError> {
        let chat = &msg.chat_id;
        let decision = parse_command(
            &msg.content.text,
            msg.content.content_type == MessageContentType::Command,
        );
        if decision == Choice::Help {
            return Ok(Plan::reply(
                "/new [正文] 新开窗口并保留历史（/reset、/clear 同效）
/status 查看窗口和助手
/help 查看帮助
其他内容直接发给助手。",
            ));
        }
        let current = self.sessions.current(owner, user, chat).await?;
        let (new, text) = match decision {
            Choice::Help => unreachable!(),
            Choice::New(body) => (true, body),
            Choice::Current(body) => (false, body),
            Choice::Status => (false, ""),
        };
        let current_id = current.as_ref().and_then(|s| s.conversation_id.as_deref());
        let mut deleted = !new && current.is_some() && current_id.is_none();
        let mut notice = new.then(|| "已新开窗口，之前的窗口和记录都还在。".to_owned());
        let mut destination = None;
        let mut quote = crate::quote::Quote::default();
        if !new {
            // Status previews a plain reply. It neither consumes a push nor follows its own quote.
            let preview = decision == Choice::Status;
            if !preview && let Some(value) = &msg.raw {
                quote = serde_json::from_value(value.clone()).unwrap_or_default();
            }
            let pushes = self.sender.weixin_pushes(owner, chat).await?;
            let svc = &self.messages.conversation_svc;
            let repo = svc.conversation_repo();
            let hits = quote.matches(owner, &pushes, repo.as_ref()).await?;
            let candidate = latest(&pushes, msg.timestamp);
            let mut activity = Activity {
                id: current_id,
                last_reply: current.as_ref().map_or(0, |s| s.last_activity),
                ..Default::default()
            };
            if let Some(id) = current_id
                && candidate.is_some_and(|(target, at)| target != id && at > activity.last_reply)
                && hits.is_empty()
                && !quote.readable()
                && repo.get(owner, id).await?.is_some()
            {
                activity.latest_text = repo
                    .latest_message_of_type(owner, id, "text")
                    .await?
                    .map_or(0, |m| m.created_at);
                let runtime = svc.runtime_summary_for(id).await;
                activity.busy = runtime.is_processing || runtime.pending_confirmations > 0;
            }
            let route = choose(&hits, quote.readable(), candidate, activity, msg.timestamp);
            let mut next_name = None;
            match route {
                Route::Switch(id) | Route::Protect(id) => match self.messages.check_window(owner, id).await {
                    Ok(title) => {
                        let name = safe_name(&title);
                        if matches!(route, Route::Switch(_)) {
                            next_name = Some(name.to_owned());
                            notice = Some(format!("已切到《{name}》。"));
                            destination = Some(id.to_owned());
                            deleted = false;
                        } else {
                            notice = Some(format!("刚送达的《{name}》在另一窗口，引用其中一段即可切过去。"));
                        }
                    }
                    Err(ChannelError::WindowDeleted) if matches!(route, Route::Switch(_)) => {
                        deleted = true;
                    }
                    Err(
                        e @ (ChannelError::WindowForbidden
                        | ChannelError::WindowPending
                        | ChannelError::WindowBusy
                        | ChannelError::WindowDeleted),
                    ) => {
                        if !preview && matches!(route, Route::Switch(_)) {
                            return Ok(Plan::reply(e.to_string()));
                        }
                    }
                    Err(e) => return Err(e),
                },
                Route::Ambiguous => {
                    notice = Some("多篇推送都含有这段内容，已留在当前窗口。请换一段更有特征的文字引用。".into())
                }
                Route::Stay => {}
            }
            if preview {
                return self
                    .status(owner, current.as_ref(), next_name.as_deref(), deleted)
                    .await;
            }
        }
        let session = if let Some(id) = destination {
            self.sessions.replace_binding(owner, user, chat, &id).await?
        } else {
            if !new
                && !deleted
                && let Some(id) = current_id
            {
                match self.messages.check_window(owner, id).await {
                    Ok(_) => (),
                    Err(ChannelError::WindowDeleted) => deleted = true,
                    Err(
                        e @ (ChannelError::WindowForbidden | ChannelError::WindowPending | ChannelError::WindowBusy),
                    ) => {
                        if let Some(note) = notice
                            && let Some(s) = &current
                        {
                            self.sessions.touch(owner, &s.id, msg.timestamp).await?;
                            return Ok(Plan::reply(format!("{note}\n{e}")));
                        }
                        return Ok(Plan::reply(e.to_string()));
                    }
                    Err(e) => return Err(e),
                }
            }
            match current {
                Some(s) if !new && !deleted => s,
                _ => {
                    let id = self.messages.open_window(owner, Some(chat), PluginType::Weixin).await?;
                    match self.sessions.replace_binding(owner, user, chat, &id).await {
                        Ok(s) => s,
                        Err(err) => {
                            if self.messages.conversation_svc.delete(owner, &id).await.is_err() {
                                tracing::error!("failed to remove unbound WeChat window");
                            }
                            return Err(err);
                        }
                    }
                }
            }
        };
        // A catch-up accepted while resolving this input must remain eligible next time.
        self.sessions.touch(owner, &session.id, msg.timestamp).await?;
        Ok(Plan {
            notice: if deleted {
                Some("原窗口已删除或未绑定，已新开微信默认窗口。".into())
            } else {
                notice
            },
            send: (!text.is_empty()).then(|| (session, quote.append_to(text))),
        })
    }

    async fn status(
        &self,
        owner: &str,
        current: Option<&AssistantSessionRow>,
        next: Option<&str>,
        deleted: bool,
    ) -> Result<Plan, ChannelError> {
        let svc = &self.messages.conversation_svc;
        // ConversationService::get may persist project backfills. Use the read-only row.
        let row = match current.and_then(|s| s.conversation_id.as_deref()) {
            Some(id) => svc.conversation_repo().get(owner, id).await?,
            None => None,
        };
        let preview = if deleted {
            Some("下一条消息：原窗口已删除，将新开微信默认窗口".to_owned())
        } else {
            next.map(|name| format!("下一条消息：将切到《{name}》"))
        };
        let Some(row) = row else {
            if let Some(next) = preview {
                return Ok(Plan::reply(format!("尚未绑定窗口。{next}。也可发送 /new。")));
            }
            return Ok(Plan::reply(
                "尚未绑定窗口。下一条消息将使用微信默认助手新开窗口，也可发送 /new。",
            ));
        };
        if row.user_id != owner
            || aionui_api_types::TeamSessionBinding::team_id_marker_from_extra_str(&row.extra).is_some()
        {
            return Ok(Plan::reply(ChannelError::WindowForbidden.to_string()));
        }
        let runtime = svc.runtime_summary_for(&row.id).await;
        let state = if runtime.pending_confirmations > 0 {
            "等待确认"
        } else if runtime.is_processing {
            "处理中"
        } else {
            "空闲"
        };
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or_default();
        let assistant = match extra["backend"].as_str().unwrap_or(&row.r#type) {
            "claude" => "Claude",
            "codex" => "Codex",
            "gemini" => "Gemini",
            "aionrs" => "AionRS",
            "antigravity" => "Antigravity",
            "acp" => "ACP",
            _ => "默认助手",
        };
        let display_name = self.messages.assistant_name(owner, &row.id).await?;
        let assistant = display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| safe_label(name))
            .unwrap_or(assistant);
        let name = safe_name(&row.name);
        let preview = preview.as_deref().unwrap_or("下一条消息：留在这个窗口");
        Ok(Plan::reply(format!(
            "当前窗口：{name}
助手：{assistant}
状态：{state}
{preview}。"
        )))
    }
}

// Titles can contain paths, opaque identifiers or auto-generated chat suffixes.
fn safe_label(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.chars().count() <= 32
        && !name.chars().any(char::is_control)
        && name.split_whitespace().all(safe_word)
}

fn safe_word(word: &str) -> bool {
    if let Some((prefix, rest)) = word.split_once(['（', '(']) {
        let close = if word[prefix.len()..].starts_with('（') {
            '）'
        } else {
            ')'
        };
        return rest.split_once(close).is_some_and(|(inside, suffix)| {
            (prefix.is_empty() || safe_word(prefix)) && safe_word(inside) && (suffix.is_empty() || safe_word(suffix))
        });
    }
    word.split(['·', '—', '、']).all(safe_component)
}

fn safe_component(mut part: &str) -> bool {
    if part.is_empty() {
        return false;
    }
    // Match dates and clocks as a whole so punctuation cannot join arbitrary labels.
    if part.contains(['/', '-', ':']) {
        return safe_date_or_time(part);
    }
    while let Some(ch) = part.chars().next() {
        if ('一'..='鿿').contains(&ch) {
            part = &part[ch.len_utf8()..];
        } else if ch.is_ascii_digit() || ch == '#' {
            part = part.strip_prefix('#').unwrap_or(part);
            let rest = part.trim_start_matches(|c: char| c.is_ascii_digit());
            if !(1..=4).contains(&(part.len() - rest.len())) {
                return false;
            }
            part = rest;
        } else {
            let rest = part.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let brand = &part[..part.len() - rest.len()];
            if !matches!(
                brand,
                "Antigravity" | "AionRS" | "Claude" | "Gemini" | "Codex" | "AGY" | "AI"
            ) {
                return false;
            }
            part = rest;
        }
    }
    true
}

fn safe_date_or_time(part: &str) -> bool {
    let field = |s: &str, min, max| {
        s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u8>().is_ok_and(|n| (min..=max).contains(&n))
    };
    if let Some((hour, minute)) = part.split_once(':') {
        return minute.len() == 2 && field(hour, 0, 23) && field(minute, 0, 59);
    }
    let separator = if part.contains('/') { '/' } else { '-' };
    let mut fields = part.rsplit(separator);
    let day = fields.next().unwrap_or_default();
    let month = fields.next().unwrap_or_default();
    field(month, 1, 12)
        && field(day, 1, 31)
        && fields
            .next()
            .is_none_or(|year| matches!(year.len(), 2 | 4) && year.bytes().all(|b| b.is_ascii_digit()))
        && fields.next().is_none()
}

fn safe_name(name: &str) -> &str {
    let name = name.trim();
    if name.starts_with("wx-") {
        "微信默认窗口"
    } else if safe_label(name) {
        name
    } else {
        "已绑定窗口"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_window_labels() {
        for label in [
            "每日新东西 26/12/24",
            "每日新东西 2026-12-24",
            "每日新东西（26/12/24）",
            "2026年12月24日 周报",
            "AI日报 12/24",
            "定时任务 09:00",
            "第3期 复盘",
            "主工作区3",
            "团队协作规划大师（AGY）",
            "执行大师（Codex） 1",
            "Antigravity",
            "Claude·Gemini、AionRS",
            "AI—周报 (12-24)",
            "#041",
            "2026/12/24",
            &"窗".repeat(32),
        ] {
            assert_eq!(safe_name(&format!("  {label} ")), label);
        }
        for label in [
            r"C:\ExampleWorkspace\secret",
            "C:/ExampleProject/app",
            "/etc/passwd",
            "foo/bar",
            "01a2a64c-6890-7361-93c7-9d3789242a0f",
            "7793fd8c",
            "conv_1234",
            "user@im.wechat",
            "https://example.com",
            "sk-1234567890abcdef",
            "token=abc",
            "手机 13800138000",
            "群号 123456789",
            "1798088193397",
            "2026-99-99",
            "每日\n新东西",
            &"窗".repeat(33),
            " ",
            "第12345期",
            "#12345",
            "26/12-24",
            "24:00",
            "09:60",
            "0/1",
            "12/32",
            "（AI)",
            "AI（",
            "AI/AI",
            "Codexabc",
        ] {
            assert_eq!(safe_name(label), "已绑定窗口", "{label}");
        }
        assert!(!safe_label("wx-antigravity-o9cq80_q"));
        assert_eq!(safe_name(" wx-antigravity-o9cq80_q "), "微信默认窗口");
    }

    #[test]
    fn latest_ignores_partial_settled_and_self_triggered_deliveries() {
        let records = [
            ("first", Some(100)),
            ("last", Some(200)),
            ("partial", None),
            ("same-ms", Some(300)),
            ("catchup", Some(301)),
        ]
        .into_iter()
        .map(|(id, at)| crate::push::PushRecord {
            conversation_id: id.into(),
            message_id: "m".into(),
            parts: vec![],
            complete_shown_at: at,
        })
        .collect::<Vec<_>>();
        assert_eq!(latest(&records, 100), None);
        assert_eq!(latest(&records, 300), Some(("last", 200)));
        assert_eq!(latest(&records, 302), Some(("catchup", 301)));
    }

    #[test]
    fn five_minutes_busy_activity_and_explicit_quotes_have_distinct_priorities() {
        use std::collections::HashSet;
        let current = Activity {
            id: Some("current"),
            last_reply: 100,
            ..Default::default()
        };
        let none = HashSet::new();
        let p = Some(("new", 200));
        assert_eq!(choose(&none, false, None, current, 400_000), Route::Stay);
        assert_eq!(choose(&none, false, p, Activity::default(), 201), Route::Switch("new"));
        assert_eq!(choose(&none, false, p, current, 300_099), Route::Protect("new"));
        assert_eq!(choose(&none, false, p, current, 300_100), Route::Switch("new"));
        assert_eq!(
            choose(&none, false, p, Activity { busy: true, ..current }, 400_000),
            Route::Protect("new")
        );
        assert_eq!(
            choose(
                &none,
                false,
                p,
                Activity {
                    latest_text: 200,
                    ..current
                },
                400_000
            ),
            Route::Protect("new")
        );
        assert_eq!(
            choose(
                &none,
                false,
                p,
                Activity {
                    latest_text: 199,
                    ..current
                },
                300_198
            ),
            Route::Protect("new")
        );
        assert_eq!(
            choose(
                &none,
                false,
                p,
                Activity {
                    last_reply: 200,
                    ..current
                },
                400_000
            ),
            Route::Stay
        );
        assert_eq!(
            choose(&none, false, Some(("current", 200)), current, 400_000),
            Route::Stay
        );
        assert_eq!(choose(&none, true, p, current, 400_000), Route::Stay);
        assert_eq!(
            choose(&HashSet::from(["old"]), true, p, current, 201),
            Route::Switch("old")
        );
        assert_eq!(
            choose(&HashSet::from(["old", "new"]), true, p, current, 201),
            Route::Switch("new")
        );
        assert_eq!(
            choose(&HashSet::from(["old", "other"]), true, p, current, 201),
            Route::Ambiguous
        );
        assert_eq!(
            choose(&HashSet::from(["old", "new"]), true, None, current, 201),
            Route::Ambiguous
        );
        assert_eq!(choose(&HashSet::from(["current"]), true, p, current, 201), Route::Stay);
    }

    #[test]
    fn commands_require_an_exact_first_word_and_never_reparse_the_body() {
        for cmd in ["/new", "／RESET", "/cLeAr"] {
            assert_eq!(parse_command(cmd, true), Choice::New(""));
            assert_eq!(
                parse_command(&format!("{cmd}  /new 正文"), true),
                Choice::New("/new 正文")
            );
        }
        for text in ["/newabc", "／compact", "/dev-loop  ... ", "/compact", "引用 /new"] {
            assert_eq!(parse_command(text, true), Choice::Current(text));
        }
        assert_eq!(parse_command("/new", false), Choice::Current("/new"));
        assert_eq!(parse_command("／HELP", true), Choice::Help);
        assert_eq!(parse_command("/Status", true), Choice::Status);
    }
}
