//! Incremental fold of visible text rows in (created_at, id) order.

use aionui_api_types::{ConversationTurnItem, ConversationTurnsResponse};
use aionui_db::TextMessageTurnRow;

const MAX_CHARS: usize = 120;

#[derive(serde::Deserialize)]
struct TextContent {
    content: String,
}

pub(crate) struct TurnIndex {
    keyword: Option<String>,
    result: ConversationTurnsResponse,
    // Keep only short previews, even while waiting for the first reply.
    pending: Option<(ConversationTurnItem, bool)>,
}

impl TurnIndex {
    pub(crate) fn new(keyword: Option<&str>) -> Self {
        Self {
            keyword: keyword.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase),
            result: ConversationTurnsResponse::default(),
            pending: None,
        }
    }

    pub(crate) fn push(&mut self, row: TextMessageTurnRow) {
        let question = match row.position.as_str() {
            "right" => true,
            "left" if self.pending.is_some() => false,
            _ => return,
        };
        let Ok(payload) = serde_json::from_str::<TextContent>(&row.content) else {
            return;
        };
        let mut text = String::new();
        for word in payload.content.split_whitespace() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(word);
        }
        if text.is_empty() {
            return;
        }
        let (preview, matched) = preview(&text, self.keyword.as_deref());
        if question {
            self.flush();
            self.result.total += 1;
            self.pending = Some((
                ConversationTurnItem {
                    index: self.result.total,
                    message_id: row.id,
                    msg_id: row.msg_id,
                    created_at: row.created_at,
                    question: preview,
                    answer: String::new(),
                },
                matched,
            ));
        } else if let Some((turn, keep)) = &mut self.pending {
            turn.answer = preview;
            *keep |= matched;
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some((turn, true)) = self.pending.take() {
            self.result.items.push(turn);
        }
    }

    pub(crate) fn finish(mut self) -> ConversationTurnsResponse {
        self.flush();
        self.result
    }
}

// A lowercase mapping may expand a scalar (e.g. İ). Translate the match
// back to the original character positions before slicing the original text.
fn first_match_center(text: &str, keyword: &str) -> Option<usize> {
    let start = text.to_lowercase().find(keyword)?;
    let end = start + keyword.len();
    let mut offset = 0;
    let mut first = None;
    for (i, ch) in text.chars().enumerate() {
        offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        if offset > start {
            let left = *first.get_or_insert(i);
            if offset >= end {
                return Some(left + (i + 1 - left) / 2);
            }
        }
    }
    None
}

fn preview(text: &str, keyword: Option<&str>) -> (String, bool) {
    let center = keyword.and_then(|q| first_match_center(text, q));
    let matched = keyword.is_none() || center.is_some();
    let len = text.chars().count();
    if len <= MAX_CHARS {
        return (text.to_owned(), matched);
    }

    // The ellipses count towards the wire limit.
    let start = center
        .unwrap_or_default()
        .saturating_sub(MAX_CHARS / 2)
        .min(len - MAX_CHARS);
    let end = start + MAX_CHARS;
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    let from = start + usize::from(start > 0);
    let to = end - usize::from(end < len);
    snippet.extend(text.chars().skip(from).take(to - from));
    if end < len {
        snippet.push('…');
    }
    (snippet, matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(position: &str, content: &str) -> TextMessageTurnRow {
        TextMessageTurnRow {
            id: "id".into(),
            msg_id: Some("source".into()),
            created_at: 42,
            position: position.into(),
            content: serde_json::json!({"content": content}).to_string(),
        }
    }

    #[test]
    fn skips_invalid_rows_and_only_uses_first_nonempty_reply() {
        let mut index = TurnIndex::new(Some(" \n "));
        index.push(row("left", "orphan"));
        index.push(row("right", " first\t\n question "));
        index.push(row("right", "  "));
        index.push(row("right", "second"));
        for content in ["{", "{}", r#"{"content":42}"#] {
            index.push(TextMessageTurnRow {
                content: content.into(),
                ..row("right", "")
            });
        }
        index.push(row("left", " \t"));
        index.push(row("left", " one　 reply "));
        index.push(row("left", "extra"));
        index.push(row("right", "last"));
        let result = index.finish();
        assert_eq!(result.total, 3);
        assert_eq!(result.items.len(), 3);
        assert_eq!(result.items[0].question, "first question");
        assert_eq!(result.items[0].answer, "");
        assert_eq!(result.items[1].answer, "one reply");
        assert_eq!(result.items[2].answer, "");
    }

    #[test]
    fn full_text_search_centers_first_hit_and_preserves_history_index() {
        let mut index = TurnIndex::new(Some(" nEeDle "));
        index.push(row("right", "skip"));
        index.push(row("left", "first"));
        index.push(row("left", "needle"));
        index.push(row("right", &"🦀".repeat(121)));
        index.push(row(
            "left",
            &format!("{}NEEDle{}needle", "İ".repeat(135), "文".repeat(200)),
        ));
        index.push(row("right", "Needle"));
        let result = index.finish();
        assert_eq!(result.total, 3);
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.items[0].index, 2);
        assert_eq!(result.items[0].question, format!("{}…", "🦀".repeat(119)));
        assert_eq!(
            result.items[0].answer,
            format!("…{}NEEDle{}…", "İ".repeat(56), "文".repeat(56))
        );
        assert_eq!(result.items[1].index, 3);
        assert_eq!(result.items[1].question, "Needle");
    }

    #[test]
    fn unicode_preview_includes_ellipses_in_limit() {
        assert_eq!(preview(&"🦀".repeat(120), None).0, "🦀".repeat(120));
        let text = format!("首{}尾", "界".repeat(150));
        assert_eq!(preview(&text, Some("首")).0, format!("首{}…", "界".repeat(118)));
        assert_eq!(preview(&text, Some("尾")).0, format!("…{}尾", "界".repeat(118)));
        assert_eq!(
            preview(&text, Some("missing")),
            (format!("首{}…", "界".repeat(118)), false)
        );
    }
}
