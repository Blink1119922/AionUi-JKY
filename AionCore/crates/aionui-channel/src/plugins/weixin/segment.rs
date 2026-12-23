use super::api::WeixinApi;
use super::types::SendMessageRequest;
use uuid::Uuid;

const UTF16_LIMIT: usize = 4000;
const JSON_LIMIT: usize = 14_000;

/// Measure the exact request with an empty text field. Only the escaped
/// string contents (excluding its two quotes) change when filling it in.
pub(super) fn next_request(to: &str, text: &str, token: &str) -> Option<(SendMessageRequest, usize)> {
    let mut request = WeixinApi::request(to, "", Some(token), Uuid::new_v4().to_string());
    let overhead = serde_json::to_vec(&request).ok()?.len();
    let cut = next_cut(text, overhead)?;
    request.msg.item_list[0].text_item.as_mut()?.text = text[..cut].to_owned();
    Some((request, cut))
}

fn next_cut(text: &str, overhead: usize) -> Option<usize> {
    let budget = JSON_LIMIT.checked_sub(overhead)?;
    let mut units = 0;
    let ends: Vec<_> = text
        .char_indices()
        .take_while(|(_, ch)| {
            units += ch.len_utf16();
            units <= UTF16_LIMIT
        })
        .map(|(start, ch)| start + ch.len_utf8())
        .collect();
    let fits = |&end: &usize| serde_json::to_vec(&text[..end]).is_ok_and(|bytes| bytes.len() - 2 <= budget);
    let mut end = *ends.last()?;
    if !fits(&end) {
        end = ends[ends.partition_point(fits).checked_sub(1)?];
    }
    if end == text.len() {
        return Some(end);
    }
    let prefix = &text[..end];
    Some(if let Some(at) = prefix.rfind("\n\n") {
        at + 2
    } else if let Some(at) = prefix.rfind('\n') {
        at + 1
    } else if let Some((at, ch)) = prefix.rmatch_indices(['。', '！', '？', '.', '!', '?']).next() {
        at + ch.len()
    } else {
        end
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_message_then_break_priority() {
        for (head, expected) in [("A\n\nB\nC。D", "A\n\n"), ("A\nB\nC！D", "A\nB\n"), ("A.B？C", "A.B？")] {
            assert_eq!(next_cut(head, 200), Some(head.len()));
            let long = format!("{head}{}", "x".repeat(4000));
            assert_eq!(next_cut(&long, 200), Some(expected.len()));
        }
        assert_eq!(next_cut(&"🌏".repeat(2001), 200), Some(8000));
        assert_eq!(next_cut("a", 13999), Some(1));
        assert_eq!(next_cut("a", 14000), None);
        assert_eq!(next_cut("", 0), None);
    }

    #[test]
    fn respects_wire_budget_and_reconstructs_source() {
        let token = "\\\"\u{1}".repeat(800);
        let text = format!(
            "{}\n\n{}{}",
            "λ < 1 > 0 **原文** 🌏".repeat(700),
            "\u{0}".repeat(3999),
            "文".repeat(4000)
        );
        let mut rest = text.as_str();
        let mut rebuilt = String::new();
        let mut parts = 0;
        while !rest.is_empty() {
            let (request, consumed) = next_request("wx", rest, &token).unwrap();
            let wire = serde_json::to_vec(&request).unwrap();
            assert!(wire.len() <= 14000);
            let piece = &request.msg.item_list[0].text_item.as_ref().unwrap().text;
            assert!(piece.encode_utf16().count() <= 4000);
            assert_eq!(piece.len(), consumed);
            rebuilt.push_str(piece);
            rest = &rest[consumed..];
            parts += 1;
        }
        assert!(parts > 4);
        assert_eq!(rebuilt, text);
        assert!(next_request("wx", "x", &"x".repeat(14000)).is_none());
    }
}
