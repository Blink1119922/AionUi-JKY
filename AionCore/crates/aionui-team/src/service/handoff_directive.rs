use std::collections::HashSet;
use std::sync::LazyLock;

use aionui_api_types::AutoResetBlockReason;
use regex::Regex;

static PATH_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"`([^`]+)`|"([^"]+)"|'([^']+)'|\[[^\]]*\]\(\s*<?([^)>]+)>?\s*\)|([^\s`"']+)"#)
        .expect("valid handoff path token pattern")
});

#[derive(Debug, PartialEq, Eq)]
enum SourceDirective {
    None,
    MissingPath,
    Single(String),
    Ambiguous(Vec<String>),
}

impl SourceDirective {
    fn into_paths(self) -> Vec<String> {
        match self {
            Self::None | Self::MissingPath => Vec::new(),
            Self::Single(path) => vec![path],
            Self::Ambiguous(paths) => paths,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HandoffDecision {
    NoHandoff,
    UsePath(String),
    Blocked(AutoResetBlockReason, Vec<String>),
}

pub(super) fn resolve_handoff(mailbox: Option<&str>, assistant: Option<&str>) -> HandoffDecision {
    use AutoResetBlockReason::{AmbiguousPaths, MissingPath};
    use HandoffDecision::{Blocked, NoHandoff, UsePath};
    use SourceDirective::{Ambiguous, MissingPath as Missing, None as Absent, Single};

    let mailbox = mailbox.map_or(Absent, parse_source);
    let assistant = assistant.map_or(Absent, parse_source);
    match (mailbox, assistant) {
        (Absent, Absent) => NoHandoff,
        (Single(path), Absent | Missing) | (Absent, Single(path)) => UsePath(path),
        (Single(mailbox_path), Single(assistant_path)) => {
            if normalized_path(&mailbox_path) == normalized_path(&assistant_path) {
                UsePath(mailbox_path)
            } else {
                Blocked(AmbiguousPaths, vec![mailbox_path, assistant_path])
            }
        }
        (mailbox @ Ambiguous(_), assistant) | (mailbox, assistant @ Ambiguous(_)) => Blocked(
            AmbiguousPaths,
            unique_paths(mailbox.into_paths().into_iter().chain(assistant.into_paths())),
        ),
        (Missing, Single(path)) => Blocked(MissingPath, vec![path]),
        (Absent | Missing, Missing) | (Missing, Absent) => Blocked(MissingPath, Vec::new()),
    }
}

fn parse_source(text: &str) -> SourceDirective {
    let mut fence = None;
    let mut explicit = false;
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = without_mentions(line.trim_start());
        let ticks = line.bytes().take_while(|byte| *byte == b'`').count();
        if let Some(open_ticks) = fence {
            if ticks >= open_ticks && line[ticks..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if ticks >= 3 {
            fence = Some(ticks);
            continue;
        }
        let Some(body) = directive_body(line) else {
            continue;
        };
        explicit = true;
        for token in PATH_TOKEN.captures_iter(body) {
            let path = match token.get(5) {
                Some(bare) => bare.as_str().trim_end_matches([',', ';', '。', '；', '、', ')', '）']),
                None => (1..=4)
                    .find_map(|index| token.get(index))
                    .map_or("", |matched| matched.as_str().trim()),
            };
            if path
                .get(path.len().saturating_sub(3)..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".md"))
            {
                paths.push(path.to_owned());
            }
        }
    }
    if !explicit {
        return SourceDirective::None;
    }
    let mut paths = unique_paths(paths);
    match paths.len() {
        0 => SourceDirective::MissingPath,
        1 => SourceDirective::Single(paths.remove(0)),
        _ => SourceDirective::Ambiguous(paths),
    }
}

fn without_mentions(mut line: &str) -> &str {
    while let Some(after_at) = line.strip_prefix('@') {
        let token_len = after_at.find(char::is_whitespace).unwrap_or(after_at.len());
        if token_len == 0 {
            break;
        }
        line = after_at[token_len..].trim_start();
    }
    line
}

fn directive_body(line: &str) -> Option<&str> {
    if let Some(rest) = strip_ascii_prefix(line, "[handoff]")
        && rest
            .chars()
            .next()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, ':' | '：'))
    {
        return Some(rest.trim_start().trim_start_matches([':', '：']).trim_start());
    }
    let rest = strip_ascii_prefix(line, "handoff_path")?;
    rest.strip_prefix(':')
        .or_else(|| rest.strip_prefix('：'))
        .map(str::trim_start)
}

fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

fn unique_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(normalized_path(path)))
        .collect()
}

fn normalized_path(raw: &str) -> String {
    let mut key = local_handoff_path(raw)
        .unwrap_or_else(|| raw.to_owned())
        .replace('\\', "/");
    if has_drive_letter(&key) {
        key[..1].make_ascii_lowercase();
    }
    key
}

fn has_drive_letter(path: &str) -> bool {
    path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && path.as_bytes().get(1) == Some(&b':')
}

pub(super) fn local_handoff_path(raw: &str) -> Option<String> {
    let Some(rest) = strip_ascii_prefix(raw, "file:") else {
        return Some(raw.to_owned());
    };
    let uri_path = rest.strip_prefix("//")?;
    if !uri_path.starts_with('/') || uri_path.starts_with("//") {
        return None;
    }
    let mut decoded = Vec::with_capacity(uri_path.len());
    let mut bytes = uri_path.bytes();
    while let Some(byte) = bytes.next() {
        let decoded_byte = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        if decoded_byte == 0 {
            return None;
        }
        decoded.push(decoded_byte);
    }
    let path = String::from_utf8(decoded).ok()?;
    if path.starts_with("//") {
        return None;
    }
    if cfg!(windows) && path.strip_prefix('/').is_some_and(has_drive_letter) {
        return Some(path[1..].to_owned());
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_explicit_unfenced_directives() {
        for text in [
            "[handoff](a.md)\n[doc](b.md)\n这里提到交接文档 c.md",
            "```markdown\n[handoff] a.md\n```",
            "Status: [handoff] a.md",
        ] {
            assert_eq!(resolve_handoff(Some(text), None), HandoffDecision::NoHandoff);
        }
        for (text, path) in [
            ("[handoff] a.md", "a.md"),
            ("  @lead [HANDOFF]: `sub/b.MD`", "sub/b.MD"),
            ("handoff_path： 'sub/c.md'", "sub/c.md"),
            ("handoff_path: \"with spaces/report.md\"", "with spaces/report.md"),
            ("[handoff] [report](sub/report.md)", "sub/report.md"),
            ("[handoff] next.md。", "next.md"),
        ] {
            assert_eq!(resolve_handoff(Some(text), None), HandoffDecision::UsePath(path.into()));
        }
    }

    #[test]
    fn distinguishes_empty_agreeing_and_conflicting_sources() {
        use AutoResetBlockReason::{AmbiguousPaths, MissingPath};
        use HandoffDecision::{Blocked, UsePath};

        assert_eq!(resolve_handoff(Some("[handoff]"), None), Blocked(MissingPath, vec![]));
        assert_eq!(
            resolve_handoff(Some("[handoff]"), Some("[handoff] suggested.md")),
            Blocked(MissingPath, vec!["suggested.md".into()])
        );
        assert_eq!(
            resolve_handoff(Some("[handoff] mailbox.md"), Some("[handoff]")),
            UsePath("mailbox.md".into())
        );
        assert_eq!(
            resolve_handoff(Some(r"[handoff] C:\notes\a.md"), Some("[handoff] c:/notes/a.md")),
            UsePath(r"C:\notes\a.md".into())
        );
        assert_eq!(
            resolve_handoff(Some("[handoff] a.md"), Some("[handoff] b.md")),
            Blocked(AmbiguousPaths, vec!["a.md".into(), "b.md".into()])
        );
        assert_eq!(
            resolve_handoff(Some("[handoff] a.md b.md"), Some("handoff_path: b.md c.md")),
            Blocked(AmbiguousPaths, vec!["a.md".into(), "b.md".into(), "c.md".into()])
        );
    }

    #[test]
    fn converts_local_file_uris_before_comparing_paths() {
        let uri = "file:///tmp/with%20space/report.md";
        assert_eq!(local_handoff_path(uri).as_deref(), Some("/tmp/with space/report.md"));
        assert_eq!(
            resolve_handoff(
                Some(&format!("[handoff] {uri}")),
                Some("[handoff] `/tmp/with space/report.md`")
            ),
            HandoffDecision::UsePath(uri.into())
        );
        assert_eq!(local_handoff_path("file://host/report.md"), None);
        assert_eq!(local_handoff_path("file:///folder/%00report.md"), None);
    }
}
