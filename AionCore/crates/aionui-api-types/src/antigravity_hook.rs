//! Contract for the Antigravity permission bridge.
//!
//! agy cannot prompt for tool permission in headless mode, and a `PreToolUse`
//! hook can only TIGHTEN a decision, never loosen one (verified). So AionUi
//! opens agy's gate with `--dangerously-skip-permissions` and registers its own
//! backend binary as the hook — making that hook the sole gatekeeper.
//!
//! The registered `hooks.json` carries NO policy: it only points at the binary.
//! Every decision is made at runtime, by the user, in AionUi.
//!
//! Flow: agy → hook process (stdin JSON) → AionUi endpoint → user's permission
//! card → decision → hook stdout JSON → agy.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// Subcommand that turns AionCore's binary into agy's hook process.
pub const ANTIGRAVITY_HOOK_SUBCOMMAND: &str = "antigravity-hook";
/// CLI flag scoping a workspace hook entry to one `(instance_id, conversation_id)` owner.
pub const ANTIGRAVITY_HOOK_OWNER_TAG_FLAG: &str = "--owner-tag";
/// CLI flag stamping the runtime registration generation so a stale session's late
/// teardown (`terminate` / `Drop`) never removes a newer generation's live hook.
pub const ANTIGRAVITY_HOOK_GEN_FLAG: &str = "--hook-gen";

const AGENTS_DIR: &str = ".agents";
const HOOKS_FILE: &str = "hooks.json";
const HOOKS_LOCK_FILE: &str = ".aionui-hooks.lock";
const LOCK_ACQUIRE_ATTEMPTS: usize = 500;
const LOCK_RETRY_SLEEP: Duration = Duration::from_millis(10);

static NEXT_HOOK_REGISTRATION_SEQ: AtomicU64 = AtomicU64::new(1);

/// How the hook process learns where to call back.
///
/// Mirrors [`crate::TeamMcpStdioConfig`]'s env-var approach: agy inherits these
/// from its own environment and passes them to the hook child process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityHookConfig {
    /// Scheme + host + port of the running AionUi backend.
    pub base_url: String,
    pub token: String,
    pub conversation_id: String,
}

impl AntigravityHookConfig {
    /// env key the hook reads to learn AionUi's base URL (scheme + host +
    /// port, e.g. `http://127.0.0.1:25808`).
    pub const ENV_BASE_URL: &'static str = "AIONUI_ANTIGRAVITY_HOOK_BASE_URL";
    /// env key the hook reads to learn its auth token.
    pub const ENV_TOKEN: &'static str = "AIONUI_ANTIGRAVITY_HOOK_TOKEN";
    /// env key the hook reads to learn which conversation it belongs to.
    pub const ENV_CONVERSATION_ID: &'static str = "AIONUI_ANTIGRAVITY_HOOK_CONVERSATION_ID";
    /// env key carrying the deterministic `(instance_id, conversation_id)` owner tag
    /// so a shared `<workspace>/.agents/hooks.json` entry only gates its owning session.
    pub const ENV_OWNER_TAG: &'static str = "AIONUI_ANTIGRAVITY_HOOK_OWNER_TAG";
    /// env key carrying the active `AntigravityHookRegistration` generation id so
    /// the hook subprocess rejects stale/clobbered generation mismatches (`B04`).
    pub const ENV_GENERATION: &'static str = "AIONUI_ANTIGRAVITY_HOOK_GENERATION";
    /// env key set on native `agy acp` spawns so any legacy unattributed workspace
    /// `antigravity-hook` entry passes through instead of blocking ACP tool execution.
    pub const ENV_TRANSPORT: &'static str = "AIONUI_ANTIGRAVITY_TRANSPORT";
    /// Header carrying [`Self::ENV_TOKEN`] on the callback request.
    pub const TOKEN_HEADER: &'static str = "x-aionui-hook-token";
    /// Name prefix under which the bridge registers itself in `hooks.json`.
    pub const HOOK_NAME: &'static str = "aionui-permission-bridge";
}

/// Deterministic SHA-256 ownership token scoping a `.agents/hooks.json` entry to
/// a specific `(instance_id, conversation_id)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityHookOwner {
    owner_tag: String,
    entry_key: String,
}

impl AntigravityHookOwner {
    pub fn new(instance_id: &str, conversation_id: &str) -> Self {
        let canonical = format!(
            "{}:{}:{}:{}",
            instance_id.len(),
            instance_id,
            conversation_id.len(),
            conversation_id
        );
        let digest = sha256_bytes(canonical.as_bytes());
        let mut owner_tag = String::with_capacity(64);
        for byte in &digest {
            use std::fmt::Write as _;
            let _ = write!(&mut owner_tag, "{byte:02x}");
        }
        let entry_key = format!("{}-{owner_tag}", AntigravityHookConfig::HOOK_NAME);
        Self { owner_tag, entry_key }
    }

    pub fn owner_tag(&self) -> &str {
        &self.owner_tag
    }

    pub fn entry_key(&self) -> &str {
        &self.entry_key
    }

    pub fn command_line(&self, hook_binary: &Path) -> String {
        self.command_line_with_generation(hook_binary, None)
    }

    pub fn command_line_with_generation(&self, hook_binary: &Path, generation_id: Option<&str>) -> String {
        match generation_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(gen_id) => format!(
                "\"{}\" {ANTIGRAVITY_HOOK_SUBCOMMAND} {ANTIGRAVITY_HOOK_OWNER_TAG_FLAG} {} {ANTIGRAVITY_HOOK_GEN_FLAG} {gen_id}",
                hook_binary.to_string_lossy(),
                self.owner_tag,
            ),
            None => format!(
                "\"{}\" {ANTIGRAVITY_HOOK_SUBCOMMAND} {ANTIGRAVITY_HOOK_OWNER_TAG_FLAG} {}",
                hook_binary.to_string_lossy(),
                self.owner_tag,
            ),
        }
    }

    pub fn entry_value(&self, hook_binary: &Path) -> serde_json::Value {
        self.entry_value_with_generation(hook_binary, None)
    }

    pub fn entry_value_with_generation(&self, hook_binary: &Path, generation_id: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "enabled": true,
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [self.handler_value(hook_binary, generation_id)],
            }],
        })
    }

    fn handler_value(&self, hook_binary: &Path, generation_id: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "type": "command",
            "command": self.command_line_with_generation(hook_binary, generation_id),
        })
    }

    /// Check whether a single hook handler's `command` string belongs to THIS
    /// `(instance_id, conversation_id)` owner using strict command-shape parsing
    /// (`R01`), rejecting wrapper scripts that merely embed the flag tokens.
    pub fn owns_command_str(&self, cmd: &str) -> bool {
        parse_managed_hook_command(cmd).is_some_and(|(tag, _)| tag == self.owner_tag.as_str())
    }

    /// Check whether a single hook handler's `command` string belongs to THIS owner
    /// AND is eligible for removal by `expected_generation`:
    /// A scoped teardown requires an explicit matching generation. Only an
    /// owner-wide teardown can remove a handler without a generation.
    fn owns_command_for_teardown(&self, cmd: &str, expected_generation: Option<&str>) -> bool {
        let Some((tag, recorded_gen)) = parse_managed_hook_command(cmd) else {
            return false;
        };
        if tag != self.owner_tag.as_str() {
            return false;
        }
        expected_generation.is_none_or(|expected| recorded_gen == Some(expected))
    }

    /// Verify that a parsed `hooks.json` entry contains at least one `PreToolUse`
    /// handler owned by THIS `(instance_id, conversation_id)`.
    pub fn owns_entry_value(&self, value: &serde_json::Value) -> bool {
        value
            .get("PreToolUse")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|group| {
                    group
                        .get("hooks")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|hooks| {
                            hooks.iter().any(|hook| {
                                hook.get("command")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|cmd| self.owns_command_str(cmd))
                            })
                        })
                })
            })
    }
}

/// Strictly parse an AionUi-managed hook command line of the form:
/// - `"<bin>" antigravity-hook --owner-tag <tag>`
/// - `"<bin>" antigravity-hook --owner-tag <tag> --hook-gen <gen>`
///
/// Also accepts an unquoted `<bin>` token without whitespace.
///
/// Rejects wrapper scripts (e.g. `/bin/sh -c "..."`, `wrapper.sh aioncore ...`)
/// and commands carrying unexpected extra tokens so cleanup/upsert never mistakes
/// a user-authored wrapper command for an AionUi-owned handler (`R01`).
fn parse_managed_hook_command(cmd: &str) -> Option<(&str, Option<&str>)> {
    fn is_separator(c: char) -> bool {
        matches!(c, ' ' | '\t')
    }

    fn is_shell_syntax(c: char) -> bool {
        c.is_control() && c != '\t'
            || matches!(
                c,
                '&' | '|' | ';' | '<' | '>' | '(' | ')' | '`' | '$' | '\'' | '"' | '^' | '%' | '!' | '#'
            )
    }

    let trimmed = cmd.trim_matches(is_separator);
    let rest = if let Some(after_open) = trimmed.strip_prefix('"') {
        let (program, rest) = after_open.split_once('"')?;
        if program.is_empty() || program.ends_with('\\') || program.contains(char::is_control) {
            return None;
        }
        rest
    } else {
        let (program, rest) = trimmed.split_at(trimmed.find(is_separator)?);
        if program.is_empty() || program.ends_with('\\') || program.contains(is_shell_syntax) {
            return None;
        }
        rest
    };
    // The separator or closing quote must be a real token boundary.
    if !rest.starts_with(is_separator) || rest.contains(is_shell_syntax) {
        return None;
    }

    let tokens: Vec<&str> = rest.split(is_separator).filter(|token| !token.is_empty()).collect();
    match tokens.as_slice() {
        [subcmd, owner_flag, owner_tag]
            if *subcmd == ANTIGRAVITY_HOOK_SUBCOMMAND
                && *owner_flag == ANTIGRAVITY_HOOK_OWNER_TAG_FLAG
                && !owner_tag.is_empty() =>
        {
            Some((*owner_tag, None))
        }
        [subcmd, owner_flag, owner_tag, gen_flag, hook_gen]
            if *subcmd == ANTIGRAVITY_HOOK_SUBCOMMAND
                && *owner_flag == ANTIGRAVITY_HOOK_OWNER_TAG_FLAG
                && !owner_tag.is_empty()
                && *gen_flag == ANTIGRAVITY_HOOK_GEN_FLAG
                && !hook_gen.is_empty() =>
        {
            Some((*owner_tag, Some(*hook_gen)))
        }
        _ => None,
    }
}

fn next_registration_generation() -> String {
    let seq = NEXT_HOOK_REGISTRATION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("g{}-{}-{}", std::process::id(), seq, uuid_like_nonce())
}

fn parse_same_process_generation_seq(gen_id: &str) -> Option<u64> {
    let rest = gen_id.strip_prefix('g')?;
    let mut parts = rest.splitn(3, '-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let seq: u64 = parts.next()?.parse().ok()?;
    let _nonce = parts.next()?;
    (pid == std::process::id()).then_some(seq)
}

/// Session-scoped `.agents/hooks.json` registration handle carried by legacy
/// direct-CLI sessions so runtime mode switches and teardown only touch their
/// own handler node (and generation) while preserving user hooks, sibling
/// event arrays, and newer session generations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityHookRegistration {
    pub workspace: PathBuf,
    pub hook_binary: PathBuf,
    pub owner: AntigravityHookOwner,
    generation_id: String,
}

impl AntigravityHookRegistration {
    pub fn new(workspace: impl Into<PathBuf>, hook_binary: impl Into<PathBuf>, owner: AntigravityHookOwner) -> Self {
        Self {
            workspace: workspace.into(),
            hook_binary: hook_binary.into(),
            owner,
            generation_id: next_registration_generation(),
        }
    }

    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    /// Upsert THIS generation's handler node inside `<workspace>/.agents/hooks.json`,
    /// preserving sibling event arrays, sibling handlers, and replacing any prior
    /// generation's handler for the same `owner`.
    pub fn upsert(&self) -> std::io::Result<()> {
        upsert_owned_hook_entry_with_generation(
            &self.workspace,
            &self.hook_binary,
            &self.owner,
            Some(&self.generation_id),
        )
    }

    /// Remove ONLY the handler node matching THIS `(owner, generation_id)` so a
    /// stale session's late `Drop`/`terminate` never deletes a newer generation's hook.
    pub fn remove(&self) -> std::io::Result<bool> {
        remove_owned_hook_entry_with_generation(&self.workspace, &self.owner, Some(&self.generation_id))
    }

    /// Remove ANY handler node owned by `self.owner` regardless of `--hook-gen`.
    /// Used at factory startup when switching a conversation to `agy acp` or opening
    /// a fresh `yolo` session after `WorkerTaskManager` has drained prior generations.
    pub fn remove_all_owned(&self) -> std::io::Result<bool> {
        remove_owned_hook_entry(&self.workspace, &self.owner)
    }
}

struct HooksFileLockGuard {
    file: File,
}

impl Drop for HooksFileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_hooks_lock(agents_dir: &Path) -> std::io::Result<HooksFileLockGuard> {
    let lock_path = agents_dir.join(HOOKS_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    for attempt in 0..LOCK_ACQUIRE_ATTEMPTS {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(HooksFileLockGuard { file }),
            Err(err) if attempt + 1 < LOCK_ACQUIRE_ATTEMPTS => {
                let _ = err;
                std::thread::sleep(LOCK_RETRY_SLEEP);
            }
            Err(err) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("timed out waiting for OS hooks lock {}: {err}", lock_path.display()),
                ));
            }
        }
    }
    unreachable!("loop either returns or errors on final attempt")
}

fn atomic_write_hooks_map(
    agents_dir: &Path,
    hooks_path: &Path,
    map: &serde_json::Map<String, serde_json::Value>,
) -> std::io::Result<()> {
    let rendered = serde_json::to_string_pretty(&serde_json::Value::Object(map.clone()))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp_name = format!(
        ".{HOOKS_FILE}.tmp.{}.{}.{}",
        std::process::id(),
        NEXT_HOOK_REGISTRATION_SEQ.fetch_add(1, Ordering::Relaxed),
        uuid_like_nonce()
    );
    let tmp_path = agents_dir.join(tmp_name);
    {
        let mut tmp_file = File::create(&tmp_path)?;
        tmp_file.write_all(rendered.as_bytes())?;
        tmp_file.sync_all()?;
    }
    for attempt in 0..10 {
        match std::fs::rename(&tmp_path, hooks_path) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 9 => {
                std::thread::sleep(LOCK_RETRY_SLEEP);
            }
            Err(rename_err) => {
                // Never fall back to truncating `hooks_path` in place: if atomic
                // rename fails, keep the existing `hooks.json` intact and surface the error.
                let _ = std::fs::remove_file(&tmp_path);
                return Err(rename_err);
            }
        }
    }
    Ok(())
}

fn uuid_like_nonce() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Insert or update ONLY `owner`'s handler node inside `<workspace>/.agents/hooks.json`,
/// preserving every user-defined, unknown, or sibling-instance entry verbatim.
///
/// Refuses to overwrite ANY existing file that is empty, whitespace-only, or not a
/// valid JSON object so a hand-edited or partially written file is never destroyed.
pub fn upsert_owned_hook_entry(
    workspace: &Path,
    hook_binary: &Path,
    owner: &AntigravityHookOwner,
) -> std::io::Result<()> {
    upsert_owned_hook_entry_with_generation(workspace, hook_binary, owner, None)
}

pub fn upsert_owned_hook_entry_with_generation(
    workspace: &Path,
    hook_binary: &Path,
    owner: &AntigravityHookOwner,
    generation_id: Option<&str>,
) -> std::io::Result<()> {
    let agents_dir = workspace.join(AGENTS_DIR);
    std::fs::create_dir_all(&agents_dir)?;
    let _guard = acquire_hooks_lock(&agents_dir)?;
    let hooks_path = agents_dir.join(HOOKS_FILE);

    let mut map = match std::fs::read_to_string(&hooks_path) {
        Ok(raw) if raw.trim().is_empty() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "existing {} is empty; refusing to overwrite user configuration",
                    hooks_path.display()
                ),
            ));
        }
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(serde_json::Value::Object(obj)) => obj,
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "existing {} is not a JSON object; refusing to overwrite user configuration",
                        hooks_path.display()
                    ),
                ));
            }
            Err(err) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "existing {} contains invalid JSON ({err}); refusing to overwrite user configuration",
                        hooks_path.display()
                    ),
                ));
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => return Err(err),
    };

    let desired_cmd = owner.command_line_with_generation(hook_binary, generation_id);
    if !owner.owns_command_str(&desired_cmd) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "hook executable or generation cannot be represented as a managed hook command",
        ));
    }
    let desired_handler = owner.handler_value(hook_binary, generation_id);
    let incoming_same_pid_seq = generation_id.and_then(parse_same_process_generation_seq);

    match map.get_mut(owner.entry_key()) {
        None => {
            map.insert(
                owner.entry_key().to_owned(),
                owner.entry_value_with_generation(hook_binary, generation_id),
            );
        }
        Some(existing_val) => {
            let Some(entry_obj) = existing_val.as_object_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "hook key {} in {} is not a JSON object; refusing to overwrite",
                        owner.entry_key(),
                        hooks_path.display()
                    ),
                ));
            };
            let mut changed_any = false;
            // `B02`: fail closed without modifying user configuration if our hook
            // container was explicitly disabled (`enabled != true`).
            match entry_obj.get("enabled") {
                None => {
                    entry_obj.insert("enabled".to_owned(), serde_json::Value::Bool(true));
                    changed_any = true;
                }
                Some(serde_json::Value::Bool(true)) => {}
                Some(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "hook key {} in {} has enabled != true; refusing to launch without active approval gate",
                            owner.entry_key(),
                            hooks_path.display()
                        ),
                    ));
                }
            }
            let pre_tool_use = entry_obj
                .entry("PreToolUse".to_owned())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            let Some(groups) = pre_tool_use.as_array_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "PreToolUse under {} in {} is not an array; refusing to overwrite",
                        owner.entry_key(),
                        hooks_path.display()
                    ),
                ));
            };

            // Pre-flight validation (`B02` + `B04`):
            // 1) Reject stale generation writes if a newer generation from this process is already present;
            // 2) Reject if our owned handler (or its group) was explicitly disabled or moved under a non-wildcard matcher (`matcher != "*"`).
            for group in groups.iter() {
                let is_wildcard = group.get("matcher").and_then(serde_json::Value::as_str) == Some("*");
                let group_disabled = group
                    .get("enabled")
                    .is_some_and(|v| v != &serde_json::Value::Bool(true));
                let Some(hooks_arr) = group.get("hooks").and_then(serde_json::Value::as_array) else {
                    continue;
                };
                for hook in hooks_arr {
                    let Some(cmd) = hook.get("command").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    if !owner.owns_command_str(cmd) {
                        continue;
                    }
                    if let (Some(in_seq), Some(existing_seq)) = (
                        incoming_same_pid_seq,
                        parse_managed_hook_command(cmd)
                            .and_then(|(_, recorded_gen)| recorded_gen)
                            .and_then(parse_same_process_generation_seq),
                    ) && existing_seq > in_seq
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            format!(
                                "stale hook generation (seq {in_seq}) superseded by active generation (seq {existing_seq})"
                            ),
                        ));
                    }
                    let hook_disabled = hook.get("enabled").is_some_and(|v| v != &serde_json::Value::Bool(true));
                    if group_disabled || hook_disabled {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "owned hook handler under {} in {} has enabled != true; refusing to launch without active approval gate",
                                owner.entry_key(),
                                hooks_path.display()
                            ),
                        ));
                    }
                    if !is_wildcard {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "owned hook handler under {} in {} has non-wildcard matcher; refusing to launch partially gated",
                                owner.entry_key(),
                                hooks_path.display()
                            ),
                        ));
                    }
                }
            }

            // `B01`: Surgically update ONLY `"type"` and `"command"` on our matching
            // handler object inside a wildcard (`"matcher": "*"`) group so any custom
            // user fields attached to that handler object, sibling handlers, and
            // sibling groups survive intact.
            let mut replaced_in_place = false;
            for group in groups.iter_mut() {
                if group.get("matcher").and_then(serde_json::Value::as_str) != Some("*") {
                    continue;
                }
                let Some(hooks_arr) = group.get_mut("hooks").and_then(serde_json::Value::as_array_mut) else {
                    continue;
                };
                let mut i = 0;
                while i < hooks_arr.len() {
                    let is_ours = hooks_arr[i]
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|cmd| owner.owns_command_str(cmd));
                    if is_ours {
                        if !replaced_in_place {
                            let Some(hook_obj) = hooks_arr[i].as_object_mut() else {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "owned hook handler is not a JSON object",
                                ));
                            };
                            let already_exact = hook_obj.get("type").and_then(serde_json::Value::as_str)
                                == Some("command")
                                && hook_obj.get("command").and_then(serde_json::Value::as_str)
                                    == Some(desired_cmd.as_str());
                            if !already_exact {
                                hook_obj.insert("type".to_owned(), serde_json::Value::String("command".to_owned()));
                                hook_obj.insert("command".to_owned(), serde_json::Value::String(desired_cmd.clone()));
                                changed_any = true;
                            }
                            replaced_in_place = true;
                            i += 1;
                        } else if hooks_arr[i]
                            .as_object()
                            .is_some_and(|o| o.keys().all(|k| k == "type" || k == "command"))
                        {
                            hooks_arr.remove(i);
                            changed_any = true;
                        } else {
                            // Duplicate carries user custom fields: update its command in place rather than dropping user fields.
                            if let Some(hook_obj) = hooks_arr[i].as_object_mut() {
                                hook_obj.insert("type".to_owned(), serde_json::Value::String("command".to_owned()));
                                hook_obj.insert("command".to_owned(), serde_json::Value::String(desired_cmd.clone()));
                                changed_any = true;
                            }
                            i += 1;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            if !replaced_in_place {
                groups.push(serde_json::json!({
                    "matcher": "*",
                    "hooks": [desired_handler],
                }));
                changed_any = true;
            }
            if !changed_any {
                return Ok(());
            }
        }
    }

    atomic_write_hooks_map(&agents_dir, &hooks_path, &map)
}

/// Remove ONLY `owner`'s handler node(s) from `<workspace>/.agents/hooks.json`.
///
/// - If `.agents/hooks.json` is absent, returns `Ok(false)` without creating `.agents/`.
/// - If `.agents/hooks.json` cannot be parsed as a JSON object or does not carry a
///   matching handler node, leaves the file untouched (`Ok(false)`).
/// - Preserves any non-matching handlers in the same `PreToolUse` group, any pre-existing
///   empty user groups (`B01`), any sibling groups, and any sibling event keys (`PostToolUse`).
/// - Deletes `hooks.json` ONLY when the top-level object becomes completely empty.
pub fn remove_owned_hook_entry(workspace: &Path, owner: &AntigravityHookOwner) -> std::io::Result<bool> {
    remove_owned_hook_entry_with_generation(workspace, owner, None)
}

pub fn remove_owned_hook_entry_with_generation(
    workspace: &Path,
    owner: &AntigravityHookOwner,
    expected_generation: Option<&str>,
) -> std::io::Result<bool> {
    let owned_key = owner.entry_key();
    remove_matching_commands_locked(
        workspace,
        |key| key == owned_key,
        |_key, cmd| owner.owns_command_for_teardown(cmd, expected_generation),
    )
}

fn read_existing_hooks_map_fail_closed(
    hooks_path: &Path,
) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    match std::fs::read_to_string(hooks_path) {
        Ok(raw) if raw.trim().is_empty() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "existing {} is empty; refusing to overwrite user configuration",
                hooks_path.display()
            ),
        )),
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(serde_json::Value::Object(obj)) => Ok(obj),
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "existing {} is not a JSON object; refusing to overwrite user configuration",
                    hooks_path.display()
                ),
            )),
            Err(err) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "existing {} contains invalid JSON ({err}); refusing to overwrite user configuration",
                    hooks_path.display()
                ),
            )),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(err) => Err(err),
    }
}

fn extract_wildcard_commands_from_body(
    raw_body: &str,
) -> std::io::Result<Vec<(String, serde_json::Value, Vec<String>)>> {
    let parsed: serde_json::Value = serde_json::from_str(raw_body).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("legacy permission_hook_body is not valid JSON: {e}"),
        )
    })?;
    let Some(body_map) = parsed.as_object() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "legacy permission_hook_body must be a JSON object",
        ));
    };
    if body_map.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "legacy permission_hook_body must contain at least one hook entry",
        ));
    }
    let mut entries = Vec::with_capacity(body_map.len());
    for (key, val) in body_map {
        let Some(entry_obj) = val.as_object() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("legacy hook entry {key} is not an object"),
            ));
        };
        if entry_obj.get("enabled") != Some(&serde_json::Value::Bool(true)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("legacy hook entry {key} does not have enabled=true"),
            ));
        }
        let Some(groups) = entry_obj.get("PreToolUse").and_then(serde_json::Value::as_array) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("legacy hook entry {key} is missing PreToolUse array"),
            ));
        };
        if groups.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("legacy hook entry {key} has empty PreToolUse array"),
            ));
        }
        // `J01`: validate EVERY declared group and handler under each key strictly —
        // never silently skip a disabled or non-wildcard group/handler in a mixed body.
        let mut key_commands = Vec::new();
        for group in groups {
            let Some(group_obj) = group.as_object() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("legacy hook entry {key} contains non-object PreToolUse group"),
                ));
            };
            if group_obj.get("matcher").and_then(serde_json::Value::as_str) != Some("*") {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("legacy hook entry {key} contains non-wildcard PreToolUse matcher"),
                ));
            }
            if group_obj
                .get("enabled")
                .is_some_and(|v| v != &serde_json::Value::Bool(true))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("legacy hook entry {key} contains disabled PreToolUse group"),
                ));
            }
            let Some(hooks) = group_obj.get("hooks").and_then(serde_json::Value::as_array) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("legacy hook entry {key} PreToolUse group is missing hooks array"),
                ));
            };
            if hooks.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("legacy hook entry {key} PreToolUse group has empty hooks array"),
                ));
            }
            for h in hooks {
                let Some(hook_obj) = h.as_object() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("legacy hook entry {key} contains non-object handler"),
                    ));
                };
                if hook_obj
                    .get("enabled")
                    .is_some_and(|v| v != &serde_json::Value::Bool(true))
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("legacy hook entry {key} contains disabled handler"),
                    ));
                }
                if hook_obj.get("type").and_then(serde_json::Value::as_str) != Some("command") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("legacy hook entry {key} contains unsupported non-command handler"),
                    ));
                }
                let Some(cmd) = hook_obj
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("legacy hook entry {key} contains empty hook command"),
                    ));
                };
                key_commands.push(cmd.to_owned());
            }
        }
        entries.push((key.clone(), val.clone(), key_commands));
    }
    Ok(entries)
}

/// Locked, non-destructive merge for legacy `permission_hook_body` callers (`B01` + `B02`):
/// acquires the OS file lock, preserves all sibling user entries/fields, verifies
/// `enabled == true` and wildcard `matcher == "*"`, and writes atomically.
pub fn upsert_legacy_hook_body(workspace: &Path, raw_body: &str) -> std::io::Result<()> {
    let body_entries = extract_wildcard_commands_from_body(raw_body)?;
    let agents_dir = workspace.join(AGENTS_DIR);
    std::fs::create_dir_all(&agents_dir)?;
    let _guard = acquire_hooks_lock(&agents_dir)?;
    let hooks_path = agents_dir.join(HOOKS_FILE);
    let mut map = read_existing_hooks_map_fail_closed(&hooks_path)?;

    let mut changed_any = false;
    for (key, body_val, key_commands) in body_entries {
        match map.get_mut(&key) {
            None => {
                map.insert(key, body_val);
                changed_any = true;
            }
            Some(existing_val) => {
                let Some(entry_obj) = existing_val.as_object_mut() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("existing hook entry {key} is not a JSON object"),
                    ));
                };
                match entry_obj.get("enabled") {
                    None => {
                        entry_obj.insert("enabled".to_owned(), serde_json::Value::Bool(true));
                        changed_any = true;
                    }
                    Some(serde_json::Value::Bool(true)) => {}
                    Some(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("existing hook entry {key} has enabled != true; refusing to launch unattended"),
                        ));
                    }
                }
                let pre_tool_use = entry_obj
                    .entry("PreToolUse".to_owned())
                    .or_insert_with(|| serde_json::Value::Array(Vec::new()));
                let Some(groups) = pre_tool_use.as_array_mut() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("PreToolUse under {key} is not an array"),
                    ));
                };
                for cmd in &key_commands {
                    for g in groups.iter() {
                        let is_wildcard = g.get("matcher").and_then(serde_json::Value::as_str) == Some("*");
                        let group_disabled = g.get("enabled").is_some_and(|v| v != &serde_json::Value::Bool(true));
                        if let Some(arr) = g.get("hooks").and_then(serde_json::Value::as_array) {
                            for h in arr {
                                if h.get("command").and_then(serde_json::Value::as_str) != Some(cmd.as_str()) {
                                    continue;
                                }
                                let hook_disabled =
                                    h.get("enabled").is_some_and(|v| v != &serde_json::Value::Bool(true));
                                if group_disabled || hook_disabled {
                                    return Err(std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!("existing legacy hook handler under {key} has enabled != true"),
                                    ));
                                }
                                if !is_wildcard {
                                    return Err(std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!("existing legacy hook handler under {key} has non-wildcard matcher"),
                                    ));
                                }
                            }
                        }
                    }
                    let already_present = groups.iter().any(|g| {
                        g.get("matcher").and_then(serde_json::Value::as_str) == Some("*")
                            && g.get("hooks").and_then(serde_json::Value::as_array).is_some_and(|arr| {
                                arr.iter().any(|h| {
                                    h.get("type").and_then(serde_json::Value::as_str) == Some("command")
                                        && h.get("command").and_then(serde_json::Value::as_str) == Some(cmd.as_str())
                                })
                            })
                    });
                    if !already_present {
                        groups.push(serde_json::json!({
                            "matcher": "*",
                            "hooks": [{ "type": "command", "command": cmd }],
                        }));
                        changed_any = true;
                    }
                }
            }
        }
    }

    if !changed_any {
        return Ok(());
    }
    atomic_write_hooks_map(&agents_dir, &hooks_path, &map)
}

/// Locked, surgical removal for legacy `permission_hook_body` callers (`B01` + `R01`):
/// matches commands strictly per owning top-level key so a user entry under another
/// top-level key reusing the same command string is NEVER modified or deleted.
pub fn remove_legacy_hook_body(workspace: &Path, raw_body: &str) -> std::io::Result<bool> {
    let Ok(body_entries) = extract_wildcard_commands_from_body(raw_body) else {
        return Ok(false);
    };
    let commands_by_key: std::collections::HashMap<String, Vec<String>> =
        body_entries.into_iter().map(|(k, _, cmds)| (k, cmds)).collect();
    remove_matching_commands_locked(
        workspace,
        |key| commands_by_key.contains_key(key),
        |key, cmd| {
            commands_by_key
                .get(key)
                .is_some_and(|cmds| cmds.iter().any(|c| c == cmd))
        },
    )
}

fn remove_matching_commands_locked(
    workspace: &Path,
    is_owned_top_key: impl Fn(&str) -> bool,
    mut predicate: impl FnMut(&str, &str) -> bool,
) -> std::io::Result<bool> {
    let agents_dir = workspace.join(AGENTS_DIR);
    let hooks_path = agents_dir.join(HOOKS_FILE);
    if !hooks_path.exists() {
        return Ok(false);
    }

    let _guard = acquire_hooks_lock(&agents_dir)?;
    let raw = match std::fs::read_to_string(&hooks_path) {
        Ok(r) => r,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    let Ok(serde_json::Value::Object(mut map)) = serde_json::from_str::<serde_json::Value>(&raw) else {
        // Unknown / hand-crafted / temporarily malformed file — never delete or clobber.
        return Ok(false);
    };

    let mut removed_any = false;

    // `B01` + `R01`:
    // 1) NEVER inspect or modify any top-level entry outside `is_owned_top_key(&key)`.
    // 2) ONLY prune a group, `PreToolUse` array, or top-level entry when THIS removal
    //    actually deleted at least one matching handler inside that container.
    let keys: Vec<String> = map.keys().cloned().collect();
    for key in keys {
        if !is_owned_top_key(&key) {
            continue;
        }
        let mut drop_top_key = false;
        if let Some(serde_json::Value::Object(entry_obj)) = map.get_mut(&key) {
            let mut removed_in_this_entry = false;
            let mut drop_pre_tool_use = false;
            if let Some(serde_json::Value::Array(groups)) = entry_obj.get_mut("PreToolUse") {
                let mut group_idx = 0;
                while group_idx < groups.len() {
                    let mut drop_group = false;
                    if let Some(group_obj) = groups[group_idx].as_object_mut()
                        && let Some(serde_json::Value::Array(hooks_arr)) = group_obj.get_mut("hooks")
                    {
                        let before = hooks_arr.len();
                        hooks_arr.retain(|hook| {
                            let is_match = hook
                                .get("command")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|cmd| predicate(&key, cmd));
                            !is_match
                        });
                        let removed_in_this_group = hooks_arr.len() != before;
                        if removed_in_this_group {
                            removed_in_this_entry = true;
                            removed_any = true;
                            if hooks_arr.is_empty() && group_obj.keys().all(|k| k == "hooks" || k == "matcher") {
                                drop_group = true;
                            }
                        }
                    }
                    if drop_group {
                        groups.remove(group_idx);
                    } else {
                        group_idx += 1;
                    }
                }
                if removed_in_this_entry && groups.is_empty() {
                    drop_pre_tool_use = true;
                }
            }
            if removed_in_this_entry && drop_pre_tool_use {
                entry_obj.remove("PreToolUse");
            }
            if removed_in_this_entry && entry_obj.keys().all(|k| k == "enabled") {
                drop_top_key = true;
            }
        }
        if drop_top_key {
            map.remove(&key);
        }
    }

    if !removed_any {
        return Ok(false);
    }

    if map.is_empty() {
        match std::fs::remove_file(&hooks_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(err),
        }
    } else {
        atomic_write_hooks_map(&agents_dir, &hooks_path, &map)?;
        Ok(true)
    }
}

/// Minimal FIPS 180-4 SHA-256 so `aionui-api-types` derives collision-free hex
/// owner tags without pulling extra crypto crates into API types.
fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((input.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// What agy writes to the hook's stdin before a tool runs.
///
/// Shape verified against a captured `PreToolUse` invocation
/// (`samples/antigravity-cli/1.1.8/pretooluse_hook_stdin_sample.json`).
/// Unknown fields are ignored so a new agy release cannot break the bridge.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityHookInput {
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub step_idx: Option<u64>,
    #[serde(default)]
    pub tool_call: AntigravityHookToolCall,
    #[serde(default)]
    pub workspace_paths: Vec<String>,
}

/// The tool agy is about to run.
///
/// `args` is deliberately opaque: each tool has its OWN argument shape
/// (`run_command` uses `CommandLine`/`Cwd`, `view_file` uses `AbsolutePath`, …),
/// and MCP calls arrive as `call_mcp_tool` with `ServerName`/`ToolName` inside.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AntigravityHookToolCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

impl AntigravityHookToolCall {
    /// Name to show the user on the permission card.
    ///
    /// agy routes every MCP tool through the single `call_mcp_tool` tool and
    /// puts the real target in the arguments, so a team conversation would
    /// otherwise ask "allow call_mcp_tool?" for every distinct action.
    pub fn display_name(&self) -> String {
        if self.name != "call_mcp_tool" {
            return self.name.clone();
        }
        match (
            self.args.get("ServerName").and_then(|v| v.as_str()),
            self.args.get("ToolName").and_then(|v| v.as_str()),
        ) {
            (Some(server), Some(tool)) => format!("{server}/{tool}"),
            (None, Some(tool)) => tool.to_owned(),
            _ => self.name.clone(),
        }
    }
}

/// What the hook writes to stdout to gate the call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityHookOutput {
    pub decision: AntigravityHookDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AntigravityHookOutput {
    pub fn allow(reason: impl Into<String>) -> Self {
        Self {
            decision: AntigravityHookDecision::Allow,
            reason: Some(reason.into()),
        }
    }

    /// Fail-closed answer. Used whenever the bridge cannot obtain a real
    /// decision — bad token, unreachable backend, a session that went away —
    /// because the alternative is letting an unapproved tool run.
    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            decision: AntigravityHookDecision::Deny,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityHookDecision {
    Allow,
    Deny,
    Ask,
    ForceAsk,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_captured_pretooluse_payload() {
        // Verbatim from the captured sample.
        let raw = r#"{
            "artifactDirectoryPath": "/Users/x/.gemini/antigravity-cli/brain/8f69e77c",
            "conversationId": "8f69e77c-3b5d-4a39-8923-628290cddaaa",
            "modelName": "gemini-3.6-flash-high",
            "stepIdx": 6,
            "toolCall": {
                "args": {"CommandLine": "echo LETMEPASS", "Cwd": "/w", "WaitMsBeforeAsync": 1000},
                "name": "run_command"
            },
            "transcriptPath": "/Users/x/logs/transcript_full.jsonl",
            "workspacePaths": ["/w"]
        }"#;
        let input: AntigravityHookInput = serde_json::from_str(raw).expect("parse");
        assert_eq!(input.conversation_id, "8f69e77c-3b5d-4a39-8923-628290cddaaa");
        assert_eq!(input.tool_call.name, "run_command");
        assert_eq!(input.tool_call.args["CommandLine"], "echo LETMEPASS");
        assert_eq!(input.step_idx, Some(6));
        assert_eq!(input.workspace_paths, vec!["/w".to_string()]);
    }

    #[test]
    fn unknown_fields_do_not_break_the_bridge() {
        // agy self-updates; a new key must not turn every tool call into a
        // parse error (which would fail-closed on everything).
        let raw = r#"{"conversationId":"c1","toolCall":{"name":"view_file","args":{}},"brandNewKey":42}"#;
        let input: AntigravityHookInput = serde_json::from_str(raw).expect("parse");
        assert_eq!(input.tool_call.name, "view_file");
    }

    #[test]
    fn an_mcp_call_is_shown_as_server_slash_tool() {
        let raw = r#"{"conversationId":"c1","toolCall":{"name":"call_mcp_tool","args":{"ServerName":"aionui-team","ToolName":"aionui_team_ping"}}}"#;
        let input: AntigravityHookInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.tool_call.display_name(), "aionui-team/aionui_team_ping");
    }

    #[test]
    fn a_plain_tool_keeps_its_own_name() {
        let raw = r#"{"conversationId":"c1","toolCall":{"name":"run_command","args":{"CommandLine":"ls"}}}"#;
        let input: AntigravityHookInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.tool_call.display_name(), "run_command");
    }

    #[test]
    fn a_malformed_mcp_call_falls_back_to_the_raw_name() {
        let raw = r#"{"conversationId":"c1","toolCall":{"name":"call_mcp_tool","args":{}}}"#;
        let input: AntigravityHookInput = serde_json::from_str(raw).unwrap();
        assert_eq!(input.tool_call.display_name(), "call_mcp_tool");
    }

    #[test]
    fn decisions_serialize_to_agys_lowercase_vocabulary() {
        let out = AntigravityHookOutput::deny("user rejected");
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(json["decision"], "deny");
        assert_eq!(json["reason"], "user rejected");

        let allow = serde_json::to_value(AntigravityHookOutput::allow("ok")).unwrap();
        assert_eq!(allow["decision"], "allow");
    }

    #[test]
    fn sha256_matches_nist_standard_vectors() {
        let to_hex = |bytes: [u8; 32]| -> String {
            let mut out = String::with_capacity(64);
            for b in bytes {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "{b:02x}");
            }
            out
        };
        assert_eq!(
            to_hex(sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn owned_hook_entries_preserve_user_hooks_unknown_entries_and_sibling_instances() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-owner-test-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        let hooks_path = dir.join(".agents/hooks.json");

        // Pre-seed user hook AND an unattributed legacy entry.
        let initial = serde_json::json!({
            "user-lint-hook": {
                "enabled": true,
                "PostToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}]
            },
            "aionui-permission-bridge": {
                "enabled": true,
                "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "\"/unknown/aioncore\" antigravity-hook"}]}]
            }
        });
        std::fs::write(&hooks_path, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

        // Two independent Core instances sharing BOTH the workspace AND the same conversation_id.
        let owner_a = AntigravityHookOwner::new("instance-a", "conv-shared");
        let owner_b = AntigravityHookOwner::new("instance-b", "conv-shared");
        assert_ne!(owner_a.entry_key(), owner_b.entry_key());

        upsert_owned_hook_entry(&dir, Path::new("/core-a/aioncore"), &owner_a).unwrap();
        upsert_owned_hook_entry(&dir, Path::new("/core-b/aioncore"), &owner_b).unwrap();

        let after_both: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(after_both["user-lint-hook"], initial["user-lint-hook"]);
        assert_eq!(
            after_both["aionui-permission-bridge"],
            initial["aionui-permission-bridge"]
        );
        assert!(owner_a.owns_entry_value(&after_both[owner_a.entry_key()]));
        assert!(owner_b.owns_entry_value(&after_both[owner_b.entry_key()]));

        // Instance B switches to `agy acp` / exits -> removes ONLY owner_b.
        assert!(remove_owned_hook_entry(&dir, &owner_b).unwrap());
        // Second remove is a harmless no-op.
        assert!(!remove_owned_hook_entry(&dir, &owner_b).unwrap());

        let after_b_removed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(after_b_removed["user-lint-hook"], initial["user-lint-hook"]);
        assert_eq!(
            after_b_removed["aionui-permission-bridge"],
            initial["aionui-permission-bridge"]
        );
        assert!(owner_a.owns_entry_value(&after_b_removed[owner_a.entry_key()]));
        assert!(after_b_removed.get(owner_b.entry_key()).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_user_hooks_json_is_never_clobbered_or_deleted() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-malformed-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        let hooks_path = dir.join(".agents/hooks.json");
        let broken = "{ user comment // invalid json";
        std::fs::write(&hooks_path, broken).unwrap();

        let owner = AntigravityHookOwner::new("inst-1", "conv-1");
        assert!(upsert_owned_hook_entry(&dir, Path::new("/opt/aioncore"), &owner).is_err());
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), broken);

        assert!(!remove_owned_hook_entry(&dir, &owner).unwrap());
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), broken);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_existing_hooks_json_fails_closed_instead_of_overwriting() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-empty-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        let hooks_path = dir.join(".agents/hooks.json");
        std::fs::write(&hooks_path, "   \n  ").unwrap();

        let owner = AntigravityHookOwner::new("inst-empty", "conv-1");
        let err = upsert_owned_hook_entry(&dir, Path::new("/opt/aioncore"), &owner)
            .expect_err("existing empty hooks.json must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), "   \n  ");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn os_file_lock_serializes_concurrent_writers_without_unlinking_lockfile() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-oslock-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        let agents_dir = dir.join(".agents");
        std::fs::create_dir_all(&agents_dir).unwrap();

        let guard = acquire_hooks_lock(&agents_dir).unwrap();
        let lock_path = agents_dir.join(HOOKS_LOCK_FILE);
        assert!(lock_path.exists());
        // While `guard` holds the OS lock, another file handle's non-blocking lock attempt must fail.
        let contender = OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
        assert!(
            contender.try_lock_exclusive().is_err(),
            "OS exclusive lock must block concurrent writer"
        );
        drop(guard);
        assert!(
            lock_path.exists(),
            "releasing OS file lock must NOT unlink shared lockfile"
        );
        contender
            .try_lock_exclusive()
            .expect("lock must be acquirable immediately after holder drops");
        let _ = contender.unlock();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn surgical_hook_ops_preserve_handler_custom_fields_empty_user_groups_and_reject_disabled_or_narrow_matcher() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-b01-b02-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        let hooks_path = dir.join(".agents/hooks.json");

        let owner = AntigravityHookOwner::new("inst-b01", "conv-b01");
        let reg_g1 = AntigravityHookRegistration::new(&dir, "/opt/aioncore-v1", owner.clone());
        reg_g1.upsert().unwrap();

        // User adds custom metadata onto our handler object AND an intentionally empty user group.
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        doc[owner.entry_key()]["PreToolUse"][0]["hooks"][0]["userCustomNote"] = serde_json::json!("keep-me");
        doc["user-placeholder-entry"] = serde_json::json!({
            "enabled": true,
            "PreToolUse": [{ "matcher": "run_command", "hooks": [] }]
        });
        std::fs::write(&hooks_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

        // `B01`: G2 upsert updates ONLY `"type"` and `"command"`, preserving `userCustomNote`!
        let reg_g2 = AntigravityHookRegistration::new(&dir, "/opt/aioncore-v2", owner.clone());
        reg_g2.upsert().unwrap();
        let after_g2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after_g2[owner.entry_key()]["PreToolUse"][0]["hooks"][0]["userCustomNote"],
            "keep-me",
            "custom user fields on the handler object must survive upsert"
        );

        // `B04`: Stale G1 upsert MUST be rejected once G2 is active!
        assert!(
            reg_g1.upsert().is_err(),
            "stale generation G1 must not overwrite newer generation G2"
        );

        // `B01`: G2 remove deletes our handler while keeping `user-placeholder-entry`'s empty `hooks: []` intact!
        assert!(reg_g2.remove().unwrap());
        let after_remove: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after_remove["user-placeholder-entry"]["PreToolUse"][0]["hooks"],
            serde_json::json!([]),
            "unrelated pre-existing empty user group must never be pruned"
        );

        // `B02`: `enabled: false` on owned entry MUST fail closed without altering user configuration!
        let mut disabled_doc = after_remove.clone();
        disabled_doc[owner.entry_key()] = serde_json::json!({
            "enabled": false,
            "PreToolUse": []
        });
        let raw_disabled = serde_json::to_string_pretty(&disabled_doc).unwrap();
        std::fs::write(&hooks_path, &raw_disabled).unwrap();
        let reg_g3 = AntigravityHookRegistration::new(&dir, "/opt/aioncore-v3", owner.clone());
        assert!(reg_g3.upsert().is_err(), "enabled=false must fail closed");
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), raw_disabled);

        // `B02`: Owned handler moved under narrow `matcher: "view_file"` MUST fail closed!
        let mut narrow_doc = after_remove.clone();
        narrow_doc[owner.entry_key()] = serde_json::json!({
            "enabled": true,
            "PreToolUse": [{
                "matcher": "view_file",
                "hooks": [{
                    "type": "command",
                    "command": owner.command_line_with_generation(Path::new("/opt/aioncore-v3"), Some(reg_g3.generation_id()))
                }]
            }]
        });
        let raw_narrow = serde_json::to_string_pretty(&narrow_doc).unwrap();
        std::fs::write(&hooks_path, &raw_narrow).unwrap();
        let reg_g4 = AntigravityHookRegistration::new(&dir, "/opt/aioncore-v4", owner.clone());
        assert!(
            reg_g4.upsert().is_err(),
            "non-wildcard matcher on owned handler must fail closed"
        );
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), raw_narrow);

        // `B02`: Owned handler itself marked `enabled: false` under wildcard group MUST also fail closed!
        let mut disabled_handler_doc = after_remove;
        disabled_handler_doc[owner.entry_key()] = serde_json::json!({
            "enabled": true,
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{
                    "type": "command",
                    "enabled": false,
                    "command": owner.command_line_with_generation(Path::new("/opt/aioncore-v4"), Some(reg_g4.generation_id()))
                }]
            }]
        });
        let raw_disabled_handler = serde_json::to_string_pretty(&disabled_handler_doc).unwrap();
        std::fs::write(&hooks_path, &raw_disabled_handler).unwrap();
        let reg_g5 = AntigravityHookRegistration::new(&dir, "/opt/aioncore-v5", owner);
        assert!(
            reg_g5.upsert().is_err(),
            "handler-level enabled=false must fail closed without overwriting user config"
        );
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), raw_disabled_handler);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owned_hook_ignores_shell_wrappers_and_removes_only_the_requested_generation() {
        let dir = std::env::temp_dir().join(format!("aionui-hook-lexical-{}", uuid_like_nonce()));
        let owner = AntigravityHookOwner::new("instance", "conversation");
        let binary = Path::new(r"C:\Program Files (x86)\AionUi\aioncore.exe");
        let registration = AntigravityHookRegistration::new(&dir, binary, owner.clone());
        registration.upsert().unwrap();
        let hooks_path = dir.join(".agents/hooks.json");
        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        let command = doc[owner.entry_key()]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(command.starts_with(&format!("\"{}\" ", binary.display())));
        let tag = owner.owner_tag();
        let suffix = format!("antigravity-hook --owner-tag {tag}");
        let wrapped = [
            format!("guard.sh&&aioncore {suffix}"),
            format!("guard.sh;aioncore {suffix}"),
            format!("guard.sh|aioncore {suffix}"),
            format!("(aioncore {suffix}"),
            format!("\"guard.sh\"&&\"aioncore\" {suffix}"),
            format!("\"aioncore\" {suffix} && guard.sh"),
            format!("\"aioncore\tpath\" {suffix}"),
            format!("\"aioncore\\\" {suffix}"),
            format!("\"aioncore\"{suffix}"),
            format!("\"aioncore\"\n{suffix}"),
            format!("aioncore {suffix} --hook-gen g;guard"),
            format!("aioncore {suffix} --hook-gen g\"tail\""),
        ];
        let mut preserved: Vec<_> = wrapped
            .iter()
            .map(|command| serde_json::json!({ "type": "command", "command": command }))
            .collect();
        let handlers = &mut doc[owner.entry_key()]["PreToolUse"][0]["hooks"];
        handlers.as_array_mut().unwrap().extend(preserved.clone());
        std::fs::write(&hooks_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        registration.upsert().unwrap();

        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        let handlers = doc[owner.entry_key()]["PreToolUse"][0]["hooks"].as_array_mut().unwrap();
        assert_eq!(&handlers[1..], preserved.as_slice());
        let old = owner.handler_value(Path::new("/opt/aioncore"), None);
        let other = owner.handler_value(Path::new("/opt/aioncore"), Some("other-generation"));
        handlers.extend([old.clone(), other.clone()]);
        preserved.extend([old, other]);
        std::fs::write(&hooks_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(registration.remove().unwrap());

        let after: serde_json::Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after[owner.entry_key()]["PreToolUse"][0]["hooks"],
            serde_json::json!(preserved)
        );
        assert!(remove_owned_hook_entry(&dir, &owner).unwrap());
        let after: serde_json::Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after[owner.entry_key()]["PreToolUse"][0]["hooks"],
            serde_json::json!(preserved[..wrapped.len()])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cross_key_cleanup_and_wrapper_commands_never_delete_user_handlers_and_mixed_legacy_body_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "aionui-hook-r01-j01-{}-{}",
            std::process::id(),
            uuid_like_nonce()
        ));
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        let hooks_path = dir.join(".agents/hooks.json");

        let owner = AntigravityHookOwner::new("inst-r01", "conv-r01");
        let reg = AntigravityHookRegistration::new(&dir, "/opt/aioncore", owner.clone());
        reg.upsert().unwrap();
        let owned_cmd = owner.command_line_with_generation(Path::new("/opt/aioncore"), Some(reg.generation_id()));

        // `R01`: Place the EXACT same command under a sibling user top-level key, AND place a user
        // wrapper command embedding our flags inside our own top-level key.
        let wrapper_cmd = format!("/usr/bin/env bash -c \"{owned_cmd}\"");
        assert!(
            !owner.owns_command_str(&wrapper_cmd),
            "wrapper command embedding flags must never match as owned handler (R01)"
        );
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        doc["user-shared-cmd"] = serde_json::json!({
            "enabled": true,
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{ "type": "command", "command": owned_cmd }]
            }]
        });
        doc[owner.entry_key()]["PreToolUse"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "type": "command", "command": wrapper_cmd }));
        std::fs::write(&hooks_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

        assert!(reg.remove().unwrap());
        let after: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after["user-shared-cmd"]["PreToolUse"][0]["hooks"][0]["command"], owned_cmd,
            "cleanup must never delete identical command under another top-level key (R01)"
        );
        assert_eq!(
            after[owner.entry_key()]["PreToolUse"][0]["hooks"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "user wrapper command inside owned key must remain untouched (R01)"
        );
        assert_eq!(
            after[owner.entry_key()]["PreToolUse"][0]["hooks"][0]["command"],
            wrapper_cmd
        );

        // `R01` legacy body: per-key removal must not cross top-level keys even when commands match.
        let shared_legacy_cmd = "\"/opt/aioncore\" antigravity-hook";
        let legacy_doc = serde_json::json!({
            "aionui-permission-bridge": {
                "enabled": true,
                "PreToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": shared_legacy_cmd }] }]
            },
            "user-other-bridge": {
                "enabled": true,
                "PreToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": shared_legacy_cmd }] }]
            }
        });
        std::fs::write(&hooks_path, serde_json::to_string_pretty(&legacy_doc).unwrap()).unwrap();
        let body_only_aionui = serde_json::json!({
            "aionui-permission-bridge": {
                "enabled": true,
                "PreToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": shared_legacy_cmd }] }]
            }
        })
        .to_string();
        assert!(remove_legacy_hook_body(&dir, &body_only_aionui).unwrap());
        let after_legacy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(after_legacy.get("aionui-permission-bridge").is_none());
        assert_eq!(
            after_legacy["user-other-bridge"]["PreToolUse"][0]["hooks"][0]["command"], shared_legacy_cmd,
            "legacy body cleanup must not delete identical command under unrelated top-level key (R01)"
        );

        // `J01`: Mixed legacy body with one valid wildcard group + one narrow/disabled group MUST fail closed.
        let mixed_narrow_body = serde_json::json!({
            "aionui-permission-bridge": {
                "enabled": true,
                "PreToolUse": [
                    { "matcher": "*", "hooks": [{ "type": "command", "command": shared_legacy_cmd }] },
                    { "matcher": "view_file", "hooks": [{ "type": "command", "command": shared_legacy_cmd }] }
                ]
            }
        })
        .to_string();
        assert!(
            upsert_legacy_hook_body(&dir, &mixed_narrow_body).is_err(),
            "mixed legacy body containing non-wildcard group must fail closed (J01)"
        );

        let mixed_disabled_body = serde_json::json!({
            "aionui-permission-bridge": {
                "enabled": true,
                "PreToolUse": [
                    { "matcher": "*", "hooks": [
                        { "type": "command", "command": shared_legacy_cmd },
                        { "type": "command", "enabled": false, "command": shared_legacy_cmd }
                    ] }
                ]
            }
        })
        .to_string();
        assert!(
            upsert_legacy_hook_body(&dir, &mixed_disabled_body).is_err(),
            "mixed legacy body containing disabled handler must fail closed (J01)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
