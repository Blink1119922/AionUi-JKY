//! Read-only Antigravity (AGY) transcript compaction scanner.
//!
//! Aligns with the host `swarm_lifecycle_guard.py` counting rules and verified
//! `agy-local.exe acp 1.5.18` transcript locations:
//! - Strictly validates `session_id` against `^[A-Za-z0-9_-]{8,128}$` before
//!   touching the filesystem and checks `canonicalize()` containment inside
//!   the candidate `brain` directory to prevent symlink/traversal escapes.
//! - Resolves candidate `brain` directories in verified priority order:
//!   1. `AIONUI_AGY_PROFILE_DIR` (`<dir>/.gemini/antigravity-cli/brain`, then
//!      `<dir>/.gemini/antigravity/brain`);
//!   2. Portable root derived upward from the resolved AGY executable path
//!      (`<ancestor>/config/profile/.gemini/antigravity-cli/brain`, then
//!      `.gemini/antigravity/brain`);
//!   3. User home directory (`USERPROFILE` / `HOME`) under
//!      `.gemini/antigravity-cli/brain`, then `.gemini/antigravity/brain`.
//! - Performs byte pre-screening for `COMPACTED_HISTORY`, skips model outputs
//!   and tool calls/responses, and counts only standalone
//!   `<COMPACTED_HISTORY>...</COMPACTED_HISTORY>` block sequences.
//! - Maintains a bounded incremental offset cache keyed by canonical file path
//!   and `(file_len, modified)`, leaving incomplete trailing JSONL lines for
//!   the next scan without double-counting or missing lines.
//! - Never logs transcript contents.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::Value;
use tracing::warn;

/// Environment variable overriding the Antigravity profile root directory.
pub const AGY_PROFILE_DIR_ENV: &str = "AIONUI_AGY_PROFILE_DIR";

/// Maximum cumulative bytes scanned from a single transcript file to prevent
/// unbounded memory/CPU usage on pathologically large transcripts.
pub const MAX_TRANSCRIPT_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum bytes buffered for a single JSONL line before skipping to the next
/// newline.
const MAX_TRANSCRIPT_LINE_BYTES: usize = 16 * 1024 * 1024;

const COMPACTED_MARKER: &[u8] = b"COMPACTED_HISTORY";
const COMPACTED_OPEN: &str = "<COMPACTED_HISTORY>";
const COMPACTED_CLOSE: &str = "</COMPACTED_HISTORY>";

const SKIP_PART_KEYS: &[&str] = &[
    "functionCall",
    "function_call",
    "functionResponse",
    "function_response",
    "tool_call",
    "tool_response",
    "tool_result",
    "function_call_output",
];

#[derive(Debug, Clone)]
struct TranscriptScanCacheEntry {
    file_len: u64,
    modified: Option<SystemTime>,
    scanned_offset: u64,
    committed_count: u64,
    total_count: u64,
}

/// Incremental, read-only AGY transcript compaction scanner.
#[derive(Debug, Default)]
pub struct AgyCompactionScanner {
    cache: Mutex<HashMap<PathBuf, TranscriptScanCacheEntry>>,
}

impl AgyCompactionScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Count compaction blocks for an AGY session using standard environment,
    /// executable-derived portable root, and user-home resolution order.
    ///
    /// Runs blocking filesystem I/O inside `tokio::task::spawn_blocking` and
    /// returns `0` if the session id is invalid, missing, unreadable, or outside
    /// every candidate `brain` root.
    pub async fn count_for_session_async(self: &Arc<Self>, session_id: String, cli_program: Option<PathBuf>) -> u64 {
        let scanner = Arc::clone(self);
        tokio::task::spawn_blocking(move || scanner.count_for_session(&session_id, cli_program.as_deref()))
            .await
            .unwrap_or(0)
    }

    /// Synchronous session count using the process environment and optional CLI path.
    pub fn count_for_session(&self, session_id: &str, cli_program: Option<&Path>) -> u64 {
        if !is_valid_agy_session_id(session_id) {
            return 0;
        }
        let profile_env = non_empty_env_path(AGY_PROFILE_DIR_ENV);
        let home_dir = effective_home_dir();
        let brain_dirs = candidate_brain_dirs(profile_env.as_deref(), cli_program, home_dir.as_deref());
        self.count_for_session_with_roots(session_id, &brain_dirs)
    }

    /// Synchronous session count against explicit candidate `brain` roots.
    pub fn count_for_session_with_roots(&self, session_id: &str, brain_dirs: &[PathBuf]) -> u64 {
        let Some(transcript_path) = resolve_transcript_path(session_id, brain_dirs) else {
            return 0;
        };
        self.count_canonical_file(&transcript_path)
    }

    /// Scan an already-validated canonical transcript path using the incremental
    /// `(path, len, modified)` offset cache.
    pub fn count_canonical_file(&self, canon_path: &Path) -> u64 {
        let Ok(metadata) = std::fs::metadata(canon_path) else {
            return 0;
        };
        if !metadata.is_file() {
            return 0;
        }
        let file_len = metadata.len();
        let modified = metadata.modified().ok();
        let key = canon_path.to_path_buf();

        let (start_offset, mut committed_count) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            match cache.get(&key) {
                Some(entry) if entry.file_len == file_len && entry.modified == modified => {
                    return entry.total_count;
                }
                Some(entry) if file_len > entry.file_len && entry.scanned_offset <= file_len => {
                    (entry.scanned_offset, entry.committed_count)
                }
                _ => (0, 0),
            }
        };

        if file_len == 0 {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(
                key,
                TranscriptScanCacheEntry {
                    file_len: 0,
                    modified,
                    scanned_offset: 0,
                    committed_count: 0,
                    total_count: 0,
                },
            );
            return 0;
        }

        let Ok(mut file) = File::open(canon_path) else {
            return 0;
        };
        if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
            return 0;
        }

        let mut reader = BufReader::new(file);
        let mut scanned_offset = start_offset;
        let mut trailing_count = 0u64;
        let mut buf = Vec::new();
        let mut cap_hit = false;

        loop {
            if scanned_offset >= MAX_TRANSCRIPT_BYTES {
                cap_hit = true;
                break;
            }
            let remaining_budget = (MAX_TRANSCRIPT_BYTES - scanned_offset) as usize;
            let line_limit = remaining_budget.min(MAX_TRANSCRIPT_LINE_BYTES);
            let read_result = read_line_bounded(&mut reader, &mut buf, line_limit);
            match read_result {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::Complete { total_bytes }) => {
                    committed_count = committed_count.saturating_add(count_compactions_in_line(&buf));
                    scanned_offset = scanned_offset.saturating_add(total_bytes as u64);
                }
                Ok(LineRead::OversizedLine { total_bytes }) => {
                    // Skip lines exceeding the per-line safety cap without
                    // buffering unbounded bytes into RAM.
                    scanned_offset = scanned_offset.saturating_add(total_bytes as u64);
                }
                Ok(LineRead::IncompleteTrailing) => {
                    // Keep `scanned_offset` before an unterminated trailing line so
                    // the next append re-reads the full line once its newline lands.
                    trailing_count = count_compactions_in_line(&buf);
                    break;
                }
                Err(_) => return 0,
            }
        }

        if cap_hit && file_len > MAX_TRANSCRIPT_BYTES {
            warn!(
                file_len,
                max_bytes = MAX_TRANSCRIPT_BYTES,
                "AGY transcript exceeded scan byte cap; returning bounded compaction count"
            );
        }

        let total_count = committed_count.saturating_add(trailing_count);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(
            key,
            TranscriptScanCacheEntry {
                file_len,
                modified,
                scanned_offset,
                committed_count,
                total_count,
            },
        );
        total_count
    }
}

/// Validates that an AGY `acp_session.session_id` matches `^[A-Za-z0-9_-]{8,128}$`,
/// rejecting path traversal (`..`), separators (`/`, `\`), drive colons, and NUL.
pub fn is_valid_agy_session_id(session_id: &str) -> bool {
    let len = session_id.len();
    (8..=128).contains(&len)
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Builds candidate AGY `brain` root directories in verified priority order:
/// 1. `AIONUI_AGY_PROFILE_DIR` override (`antigravity-cli`, then `antigravity`);
/// 2. Portable root derived upward from the resolved AGY executable path;
/// 3. User home directory (`antigravity-cli`, then `antigravity`).
pub fn candidate_brain_dirs(
    profile_dir_env: Option<&Path>,
    cli_program: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.iter().any(|existing: &PathBuf| existing == &path) {
            dirs.push(path);
        }
    };

    let push_profile_pair = |push: &mut dyn FnMut(PathBuf), profile_root: &Path| {
        push(profile_root.join(".gemini").join("antigravity-cli").join("brain"));
        push(profile_root.join(".gemini").join("antigravity").join("brain"));
    };

    if let Some(env_root) = profile_dir_env.filter(|p| !p.as_os_str().is_empty()) {
        push_profile_pair(&mut push_unique, env_root);
    }

    if let Some(cli_path) = cli_program.filter(|p| !p.as_os_str().is_empty()) {
        push_portable_brain_dirs(&mut push_unique, cli_path);
        if let Ok(canonical_cli) = std::fs::canonicalize(cli_path)
            && canonical_cli != cli_path
        {
            push_portable_brain_dirs(&mut push_unique, &canonical_cli);
        }
    }

    if let Some(home) = home_dir.filter(|p| !p.as_os_str().is_empty()) {
        push_profile_pair(&mut push_unique, home);
    }

    dirs
}

fn push_portable_brain_dirs(push: &mut dyn FnMut(PathBuf), cli_path: &Path) {
    // Walk up at most 4 ancestors from the executable path (e.g.
    // `<root>/bin/agy-local.exe` -> parent `<root>/bin`, grandparent `<root>` ->
    // `<root>/config/profile/.gemini/antigravity-cli/brain`).
    for ancestor in cli_path.ancestors().skip(1).take(4) {
        let profile = ancestor.join("config").join("profile");
        push(profile.join(".gemini").join("antigravity-cli").join("brain"));
        push(profile.join(".gemini").join("antigravity").join("brain"));
    }
}

/// Resolves `<brain>/<session_id>/.system_generated/logs/transcript.jsonl`
/// across candidate `brain` directories, enforcing `is_valid_agy_session_id`
/// and canonical containment inside the matched `brain` root.
pub fn resolve_transcript_path(session_id: &str, brain_dirs: &[PathBuf]) -> Option<PathBuf> {
    if !is_valid_agy_session_id(session_id) {
        return None;
    }

    for brain_dir in brain_dirs {
        let Ok(canon_brain) = std::fs::canonicalize(brain_dir) else {
            continue;
        };
        if !canon_brain.is_dir() {
            continue;
        }
        let candidate = brain_dir
            .join(session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !canon_file.starts_with(&canon_brain) {
            warn!(session_id, "rejected AGY transcript candidate escaping brain root");
            continue;
        }
        if canon_file.is_file() {
            return Some(canon_file);
        }
    }

    None
}

enum LineRead {
    Eof,
    Complete { total_bytes: usize },
    OversizedLine { total_bytes: usize },
    IncompleteTrailing,
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<LineRead> {
    buf.clear();
    let mut total_bytes = 0usize;
    let mut oversized = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if total_bytes == 0 {
                return Ok(LineRead::Eof);
            }
            return Ok(if oversized {
                LineRead::OversizedLine { total_bytes }
            } else {
                LineRead::IncompleteTrailing
            });
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk_len = newline_pos + 1;
            if !oversized {
                if buf.len().saturating_add(chunk_len) <= max_line_bytes {
                    buf.extend_from_slice(&available[..chunk_len]);
                } else {
                    oversized = true;
                    buf.clear();
                }
            }
            reader.consume(chunk_len);
            total_bytes = total_bytes.saturating_add(chunk_len);
            return Ok(if oversized {
                LineRead::OversizedLine { total_bytes }
            } else {
                LineRead::Complete { total_bytes }
            });
        }

        let chunk_len = available.len();
        if !oversized {
            if buf.len().saturating_add(chunk_len) <= max_line_bytes {
                buf.extend_from_slice(available);
            } else {
                oversized = true;
                buf.clear();
            }
        }
        reader.consume(chunk_len);
        total_bytes = total_bytes.saturating_add(chunk_len);
    }
}

fn count_compactions_in_line(raw_line: &[u8]) -> u64 {
    let trimmed = trim_ascii_bytes(raw_line);
    if trimmed.is_empty() || !contains_bytes(trimmed, COMPACTED_MARKER) {
        return 0;
    }

    if trimmed.starts_with(b"{") {
        let Ok(value) = serde_json::from_slice::<Value>(trimmed) else {
            return 0;
        };
        let Some(obj) = value.as_object() else {
            return 0;
        };
        let mut count = 0u64;
        for text in extract_text_for_compaction(obj) {
            count = count.saturating_add(count_compact_blocks_in_text(text));
        }
        return count;
    }

    std::str::from_utf8(trimmed)
        .map(count_compact_blocks_in_text)
        .unwrap_or(0)
}

/// Extracts host-injected text fields from a single JSONL record while skipping
/// model outputs (`source == "MODEL"`), planner responses, and tool calls/results.
fn extract_text_for_compaction(obj: &serde_json::Map<String, Value>) -> Vec<&str> {
    let mut texts = Vec::new();
    let top_type = obj.get("type").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let source = obj.get("source").and_then(Value::as_str).map(str::trim).unwrap_or("");

    if top_type.eq_ignore_ascii_case("PLANNER_RESPONSE")
        || top_type.eq_ignore_ascii_case("TOOL_CALL")
        || top_type.eq_ignore_ascii_case("TOOL_RESULT")
        || source.eq_ignore_ascii_case("MODEL")
    {
        return texts;
    }

    for key in ["text", "message", "content"] {
        match obj.get(key) {
            Some(Value::String(s)) => texts.push(s.as_str()),
            Some(Value::Object(sub)) => {
                if let Some(sub_text) = sub.get("text").and_then(Value::as_str) {
                    texts.push(sub_text);
                }
            }
            _ => {}
        }
    }

    let parts = obj
        .get("parts")
        .and_then(Value::as_array)
        .or_else(|| {
            obj.get("content")
                .and_then(Value::as_object)
                .and_then(|sub| sub.get("parts"))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            obj.get("message")
                .and_then(Value::as_object)
                .and_then(|sub| sub.get("parts"))
                .and_then(Value::as_array)
        });

    if let Some(parts) = parts {
        for part in parts {
            match part {
                Value::String(s) => texts.push(s.as_str()),
                Value::Object(map) => {
                    if should_skip_part(map) {
                        continue;
                    }
                    if let Some(ptxt) = map.get("text").and_then(Value::as_str) {
                        texts.push(ptxt);
                    }
                }
                _ => {}
            }
        }
    }

    texts
}

fn should_skip_part(part: &serde_json::Map<String, Value>) -> bool {
    if SKIP_PART_KEYS.iter().any(|key| part.contains_key(*key)) {
        return true;
    }
    part.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| SKIP_PART_KEYS.iter().any(|skip| kind.eq_ignore_ascii_case(skip)))
}

/// Counts `<COMPACTED_HISTORY>...</COMPACTED_HISTORY>` blocks ONLY when the
/// entire trimmed text consists exclusively of one or more compaction blocks
/// separated by whitespace. Ordinary prose or code mentioning the tag returns 0.
pub fn count_compact_blocks_in_text(text: &str) -> u64 {
    let mut rest = text.trim();
    if rest.is_empty() || !rest.starts_with(COMPACTED_OPEN) {
        return 0;
    }
    let mut count = 0u64;
    while !rest.is_empty() {
        let Some(after_open) = rest.strip_prefix(COMPACTED_OPEN) else {
            return 0;
        };
        let Some(close_idx) = after_open.find(COMPACTED_CLOSE) else {
            return 0;
        };
        count = count.saturating_add(1);
        rest = after_open[close_idx + COMPACTED_CLOSE.len()..].trim_start();
    }
    count
}

fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| start + idx + 1);
    &bytes[start..end]
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|val| !val.is_empty()).map(PathBuf::from)
}

fn effective_home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        non_empty_env_path("USERPROFILE").or_else(|| non_empty_env_path("HOME"))
    } else {
        non_empty_env_path("HOME").or_else(|| non_empty_env_path("USERPROFILE"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_transcript(root: &Path, subdir: &str, session_id: &str, content: &str) -> PathBuf {
        let path = root
            .join(subdir)
            .join(session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn session_id_validation_accepts_valid_and_rejects_traversal_and_illegal_chars() {
        assert!(is_valid_agy_session_id("fda10319-56f8-47e2-8540-752ca143dbb1"));
        assert!(is_valid_agy_session_id("abc_1234"));
        assert!(is_valid_agy_session_id(&"a".repeat(128)));

        for invalid in [
            "",
            "short77",
            &"a".repeat(129),
            "../etc/passwd",
            "..\\windows\\system32",
            "valid-id/../../escape",
            "valid-id\\escape",
            "C:drive-colon",
            "with.dot.inside",
            "with space id",
            "null\0byte-id",
        ] {
            assert!(!is_valid_agy_session_id(invalid), "expected rejected: {invalid:?}");
        }
    }

    #[test]
    fn standalone_compact_blocks_count_single_and_multiple_and_reject_prose() {
        assert_eq!(
            count_compact_blocks_in_text("<COMPACTED_HISTORY>summary 1</COMPACTED_HISTORY>"),
            1
        );
        assert_eq!(
            count_compact_blocks_in_text(
                "  \n<COMPACTED_HISTORY>summary 1\nline 2</COMPACTED_HISTORY>\n\n<COMPACTED_HISTORY>summary 2</COMPACTED_HISTORY>\t "
            ),
            2
        );
        assert_eq!(
            count_compact_blocks_in_text("Here is <COMPACTED_HISTORY>summary</COMPACTED_HISTORY> in prose"),
            0
        );
        assert_eq!(
            count_compact_blocks_in_text("<COMPACTED_HISTORY>summary</COMPACTED_HISTORY> trailing"),
            0
        );
        assert_eq!(count_compact_blocks_in_text("<COMPACTED_HISTORY>unclosed"), 0);
    }

    #[test]
    fn scanner_counts_host_injected_blocks_and_ignores_model_tool_and_code_mentions() {
        let dir = TempDir::new().unwrap();
        let sid = "session-12345678";
        let lines = [
            // Valid single block in host-injected message
            r#"{"type":"USER_INPUT","source":"SYSTEM","text":"<COMPACTED_HISTORY>turn 1..10</COMPACTED_HISTORY>"}"#,
            // Valid two blocks inside parts[]
            r#"{"type":"CONTEXT_INJECTION","content":{"parts":[{"text":"<COMPACTED_HISTORY>a</COMPACTED_HISTORY>\n<COMPACTED_HISTORY>b</COMPACTED_HISTORY>"}]}}"#,
            // Must skip: PLANNER_RESPONSE
            r#"{"type":"PLANNER_RESPONSE","text":"<COMPACTED_HISTORY>planner</COMPACTED_HISTORY>"}"#,
            // Must skip: TOOL_CALL
            r#"{"type":"TOOL_CALL","text":"<COMPACTED_HISTORY>tool call</COMPACTED_HISTORY>"}"#,
            // Must skip: TOOL_RESULT
            r#"{"type":"TOOL_RESULT","text":"<COMPACTED_HISTORY>tool result</COMPACTED_HISTORY>"}"#,
            // Must skip: source == MODEL
            r#"{"type":"MESSAGE","source":"MODEL","text":"<COMPACTED_HISTORY>model</COMPACTED_HISTORY>"}"#,
            // Must skip: tool/function parts
            r#"{"type":"USER_INPUT","parts":[{"functionCall":{"name":"read"},"text":"<COMPACTED_HISTORY>fc</COMPACTED_HISTORY>"},{"function_call":{},"text":"<COMPACTED_HISTORY>fc2</COMPACTED_HISTORY>"},{"functionResponse":{},"text":"<COMPACTED_HISTORY>fr</COMPACTED_HISTORY>"},{"function_response":{},"text":"<COMPACTED_HISTORY>fr2</COMPACTED_HISTORY>"},{"type":"tool_call","text":"<COMPACTED_HISTORY>tc</COMPACTED_HISTORY>"},{"type":"tool_response","text":"<COMPACTED_HISTORY>tr</COMPACTED_HISTORY>"},{"type":"tool_result","text":"<COMPACTED_HISTORY>tr2</COMPACTED_HISTORY>"},{"type":"function_call_output","text":"<COMPACTED_HISTORY>fco</COMPACTED_HISTORY>"}]}"#,
            // Must skip: ordinary prose / code mentioning the literal tag
            r#"{"type":"USER_INPUT","text":"Inspecting agy_compaction.rs: <COMPACTED_HISTORY>demo</COMPACTED_HISTORY>"}"#,
        ]
        .join("\n")
            + "\n";

        write_transcript(dir.path(), "brain", sid, &lines);
        let scanner = AgyCompactionScanner::new();
        let count = scanner.count_for_session_with_roots(sid, &[dir.path().join("brain")]);
        assert_eq!(count, 3);
    }

    #[test]
    fn scanner_handles_incremental_appends_and_incomplete_trailing_line() {
        let dir = TempDir::new().unwrap();
        let sid = "incremental-session-01";
        let path = write_transcript(
            dir.path(),
            "brain",
            sid,
            "{\"type\":\"SYSTEM\",\"text\":\"<COMPACTED_HISTORY>first</COMPACTED_HISTORY>\"}\n{\"type\":\"SYSTEM\",\"text\":\"<COMPACT",
        );

        let scanner = AgyCompactionScanner::new();
        let roots = [dir.path().join("brain")];
        assert_eq!(scanner.count_for_session_with_roots(sid, &roots), 1);

        // Append the rest of the second JSONL line.
        {
            let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"ED_HISTORY>second</COMPACTED_HISTORY>\"}\n").unwrap();
        }
        assert_eq!(scanner.count_for_session_with_roots(sid, &roots), 2);

        // Re-scanning unchanged file hits cache and returns the same count.
        assert_eq!(scanner.count_for_session_with_roots(sid, &roots), 2);
    }

    #[test]
    fn candidate_brain_dirs_follow_verified_priority_order() {
        let env_root = Path::new("/env-profile");
        let cli_path = Path::new("/portable-root/bin/agy-local.exe");
        let home_root = Path::new("/user-home");

        let dirs = candidate_brain_dirs(Some(env_root), Some(cli_path), Some(home_root));

        // 1. Env override: antigravity-cli before antigravity
        assert_eq!(dirs[0], env_root.join(".gemini/antigravity-cli/brain"));
        assert_eq!(dirs[1], env_root.join(".gemini/antigravity/brain"));

        // 2. Portable root derived upward from `<root>/bin/agy-local.exe`
        let portable_cli = PathBuf::from("/portable-root/config/profile/.gemini/antigravity-cli/brain");
        let portable_std = PathBuf::from("/portable-root/config/profile/.gemini/antigravity/brain");
        let pos_portable_cli = dirs.iter().position(|p| p == &portable_cli).expect("portable cli dir");
        let pos_portable_std = dirs.iter().position(|p| p == &portable_std).expect("portable std dir");
        assert!(pos_portable_cli < pos_portable_std);

        // 3. Home dir comes after portable roots, with antigravity-cli before antigravity
        let home_cli = home_root.join(".gemini/antigravity-cli/brain");
        let home_std = home_root.join(".gemini/antigravity/brain");
        let pos_home_cli = dirs.iter().position(|p| p == &home_cli).expect("home cli dir");
        let pos_home_std = dirs.iter().position(|p| p == &home_std).expect("home std dir");
        assert!(pos_portable_std < pos_home_cli);
        assert!(pos_home_cli < pos_home_std);
    }

    #[test]
    fn portable_antigravity_cli_takes_priority_over_standard_directory() {
        let dir = TempDir::new().unwrap();
        let sid = "priority-session-01";
        let cli_bin = dir.path().join("bin").join("agy-local.exe");
        std::fs::create_dir_all(cli_bin.parent().unwrap()).unwrap();
        std::fs::write(&cli_bin, b"").unwrap();

        let profile_root = dir.path().join("config").join("profile");
        write_transcript(
            &profile_root,
            ".gemini/antigravity-cli/brain",
            sid,
            "{\"text\":\"<COMPACTED_HISTORY>cli-1</COMPACTED_HISTORY>\"}\n{\"text\":\"<COMPACTED_HISTORY>cli-2</COMPACTED_HISTORY>\"}\n",
        );
        write_transcript(
            &profile_root,
            ".gemini/antigravity/brain",
            sid,
            "{\"text\":\"<COMPACTED_HISTORY>std-1</COMPACTED_HISTORY>\"}\n",
        );

        let dirs = candidate_brain_dirs(None, Some(&cli_bin), None);
        let scanner = AgyCompactionScanner::new();
        assert_eq!(scanner.count_for_session_with_roots(sid, &dirs), 2);
    }

    #[test]
    fn missing_transcript_and_invalid_session_id_return_zero() {
        let dir = TempDir::new().unwrap();
        let brain = dir.path().join("brain");
        std::fs::create_dir_all(&brain).unwrap();

        let scanner = AgyCompactionScanner::new();
        assert_eq!(
            scanner.count_for_session_with_roots("missing-session-01", std::slice::from_ref(&brain)),
            0
        );
        assert_eq!(scanner.count_for_session_with_roots("../escape", &[brain]), 0);
    }

    #[tokio::test]
    async fn async_scanner_counts_portable_transcript_via_spawn_blocking() {
        let dir = TempDir::new().unwrap();
        let sid = "async-portable-session-01";
        let cli_bin = dir.path().join("bin").join("agy-local.exe");
        std::fs::create_dir_all(cli_bin.parent().unwrap()).unwrap();
        std::fs::write(&cli_bin, b"").unwrap();

        let profile_root = dir.path().join("config").join("profile");
        write_transcript(
            &profile_root,
            ".gemini/antigravity-cli/brain",
            sid,
            "{\"type\":\"SYSTEM\",\"text\":\"<COMPACTED_HISTORY>1</COMPACTED_HISTORY>\"}\n{\"type\":\"SYSTEM\",\"text\":\"<COMPACTED_HISTORY>2</COMPACTED_HISTORY>\"}\n",
        );

        let scanner = Arc::new(AgyCompactionScanner::new());
        let count = scanner.count_for_session_async(sid.to_owned(), Some(cli_bin)).await;
        assert_eq!(count, 2);
    }
}
