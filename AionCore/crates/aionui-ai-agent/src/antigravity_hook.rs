//! Ownership-scoped `.agents/hooks.json` registration and callback token registry
//! for Antigravity (`agy` CLI) legacy direct-CLI sessions.
//!
//! Closed-loop R7: multiple AionCore instances (formal vs isolated test instances,
//! or sibling test Core instances sharing a workspace) and user-authored hooks can
//! coexist in `<workspace>/.agents/hooks.json`. Writes and removals MUST only touch
//! entries proven to belong to THIS `(instance_id, conversation_id)` owner, leaving
//! user hooks, sibling instances, and unattributed entries untouched.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub use aionui_api_types::{
    AntigravityHookConfig, AntigravityHookOwner, AntigravityHookRegistration, remove_owned_hook_entry,
    upsert_owned_hook_entry,
};

/// Per-conversation tokens for the permission hook's callback.
///
/// The hook runs as a separate local process, so the callback endpoint cannot
/// authenticate it with a user session. It presents this token instead, which
/// is minted when the session is built and checked when the hook calls back —
/// without it any local process could approve tool execution on the user's
/// behalf.
#[derive(Debug, Default)]
pub struct HookTokenRegistry {
    tokens: Mutex<HashMap<String, String>>,
}

impl HookTokenRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint (or replace) the token for a conversation. Replacing matters: a
    /// rebuilt session must invalidate the previous session's hooks, so a stale
    /// hook process cannot answer for the new one.
    pub fn issue(&self, conversation_id: &str) -> String {
        let token = uuid::Uuid::now_v7().to_string();
        if let Ok(mut map) = self.tokens.lock() {
            map.insert(conversation_id.to_owned(), token.clone());
        }
        token
    }

    /// Constant-time-ish check. Returns false for an unknown conversation,
    /// which is the fail-closed answer.
    pub fn verify(&self, conversation_id: &str, presented: &str) -> bool {
        let Ok(map) = self.tokens.lock() else {
            return false;
        };
        map.get(conversation_id)
            .is_some_and(|expected| expected.as_bytes() == presented.as_bytes())
    }

    pub fn revoke(&self, conversation_id: &str) {
        if let Ok(mut map) = self.tokens.lock() {
            map.remove(conversation_id);
        }
    }
}

/// Derive a deterministic Core-instance namespace combining BOTH the canonicalized
/// case-preserved `data_dir` AND `base_url` when present (`R7` / `🟡 #1`).
///
/// Preserving case avoids collisions on case-sensitive NTFS directories on Windows,
/// and combining `data_dir` with `base_url` separates sibling Core processes even in
/// synthetic setups where `data_dir` is shared or empty while listening on distinct ports.
pub fn derive_instance_hook_namespace(data_dir: &Path, base_url: Option<&str>) -> String {
    let resolved = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw).trim();
    let data_key = stripped.replace('\\', "/").trim_end_matches('/').to_owned();
    let url_key = base_url.map(str::trim).filter(|s| !s.is_empty());
    match (data_key.is_empty(), url_key) {
        (false, Some(url)) => format!("data={data_key}|url={url}"),
        (false, None) => format!("data={data_key}"),
        (true, Some(url)) => format!("url={url}"),
        (true, None) => "default-instance".to_owned(),
    }
}

/// Construct the deterministic `(instance_id, conversation_id)` hook owner.
pub fn hook_owner_for_session(data_dir: &Path, base_url: Option<&str>, conversation_id: &str) -> AntigravityHookOwner {
    let instance_ns = derive_instance_hook_namespace(data_dir, base_url);
    AntigravityHookOwner::new(&instance_ns, conversation_id)
}

/// Construct a session-scoped `.agents/hooks.json` registration handle.
pub fn session_hook_registration(
    data_dir: &Path,
    base_url: Option<&str>,
    workspace: &Path,
    hook_binary: &Path,
    conversation_id: &str,
) -> AntigravityHookRegistration {
    AntigravityHookRegistration::new(
        workspace,
        hook_binary,
        hook_owner_for_session(data_dir, base_url, conversation_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_conversation_never_verifies() {
        let reg = HookTokenRegistry::new();
        assert!(
            !reg.verify("conv-nope", "anything"),
            "unknown conversation must fail closed"
        );
    }

    #[test]
    fn issued_token_verifies_and_a_wrong_one_does_not() {
        let reg = HookTokenRegistry::new();
        let token = reg.issue("conv-1");
        assert!(reg.verify("conv-1", &token));
        assert!(!reg.verify("conv-1", "wrong"));
        // Tokens are per conversation: one session's hook cannot answer for another.
        assert!(!reg.verify("conv-2", &token));
    }

    #[test]
    fn reissue_invalidates_the_previous_token() {
        // A rebuilt session must not be answerable by a stale hook process.
        let reg = HookTokenRegistry::new();
        let old = reg.issue("conv-1");
        let new = reg.issue("conv-1");
        assert!(!reg.verify("conv-1", &old));
        assert!(reg.verify("conv-1", &new));
    }

    #[test]
    fn revoked_token_stops_verifying() {
        let reg = HookTokenRegistry::new();
        let token = reg.issue("conv-1");
        reg.revoke("conv-1");
        assert!(!reg.verify("conv-1", &token));
    }

    #[test]
    fn registers_owned_bridge_without_embedding_policy_and_quotes_spaces() {
        let ws = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let reg = session_hook_registration(
            data_dir.path(),
            Some("http://127.0.0.1:25808"),
            ws.path(),
            Path::new("/Apps/Aion UI/backend"),
            "conv-1",
        );
        reg.upsert().unwrap();

        let raw = std::fs::read_to_string(ws.path().join(".agents/hooks.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entry = &v[reg.owner.entry_key()];
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["PreToolUse"][0]["matcher"], "*");
        assert_eq!(entry["PreToolUse"][0]["hooks"][0]["type"], "command");
        let expected_cmd = format!(
            "\"/Apps/Aion UI/backend\" antigravity-hook --owner-tag {} --hook-gen {}",
            reg.owner.owner_tag(),
            reg.generation_id()
        );
        assert_eq!(entry["PreToolUse"][0]["hooks"][0]["command"], expected_cmd);
        assert!(!raw.contains("\"allow\""), "policy leaked into hooks.json");
        assert!(!raw.contains("\"deny\""), "policy leaked into hooks.json");
    }

    #[test]
    fn instance_namespace_preserves_case_and_combines_data_dir_with_base_url() {
        let ns_upper = derive_instance_hook_namespace(Path::new("/Tmp/CoreCaseA"), Some("http://127.0.0.1:4101"));
        let ns_lower = derive_instance_hook_namespace(Path::new("/Tmp/corecasea"), Some("http://127.0.0.1:4101"));
        let ns_diff_port = derive_instance_hook_namespace(Path::new("/Tmp/CoreCaseA"), Some("http://127.0.0.1:4102"));
        assert_ne!(ns_upper, ns_lower, "case-sensitive directories must not collide");
        assert_ne!(ns_upper, ns_diff_port, "distinct callback ports must not collide");
    }

    #[test]
    fn stale_generation_remove_leaves_newer_generation_and_sibling_handlers_intact() {
        let ws = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let hooks_path = ws.path().join(".agents/hooks.json");

        // Generation 1 registers its hook.
        let reg_g1 = session_hook_registration(
            data_dir.path(),
            Some("http://127.0.0.1:25808"),
            ws.path(),
            Path::new("/opt/aioncore"),
            "conv-race",
        );
        reg_g1.upsert().unwrap();

        // User adds a sibling PostToolUse event AND a sibling PreToolUse handler under the same key.
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        doc[reg_g1.owner.entry_key()]["PostToolUse"] = serde_json::json!([
            { "matcher": "*", "hooks": [{ "type": "command", "command": "./audit-post.sh" }] }
        ]);
        doc[reg_g1.owner.entry_key()]["PreToolUse"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "type": "command", "command": "./user-pre.sh" }));
        std::fs::write(&hooks_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

        // Generation 2 replaces ONLY G1's handler node with G2's generation token.
        let reg_g2 = session_hook_registration(
            data_dir.path(),
            Some("http://127.0.0.1:25808"),
            ws.path(),
            Path::new("/opt/aioncore"),
            "conv-race",
        );
        assert_ne!(reg_g1.generation_id(), reg_g2.generation_id());
        reg_g2.upsert().unwrap();

        // Stale G1 Drop/terminate runs late -> MUST NOT remove G2's handler!
        assert!(
            !reg_g1.remove().unwrap(),
            "stale generation G1 must not delete newer generation G2's live hook"
        );
        let after_g1: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let entry = &after_g1[reg_g2.owner.entry_key()];
        assert!(entry["PostToolUse"].is_array(), "sibling PostToolUse must survive");
        let hooks = entry["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 2, "both G2 handler and sibling user handler must survive");
        assert!(
            hooks
                .iter()
                .any(|h| h["command"].as_str().unwrap_or("").contains(reg_g2.generation_id()))
        );
        assert!(hooks.iter().any(|h| h["command"] == "./user-pre.sh"));

        // Now G2 itself tears down -> removes ONLY G2's handler while preserving user handlers/events!
        assert!(reg_g2.remove().unwrap());
        let after_g2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let entry_after_g2 = &after_g2[reg_g2.owner.entry_key()];
        assert!(entry_after_g2["PostToolUse"].is_array());
        let remaining_hooks = entry_after_g2["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(remaining_hooks.len(), 1);
        assert_eq!(remaining_hooks[0]["command"], "./user-pre.sh");
    }

    #[test]
    fn preserves_user_hooks_unknown_entries_and_sibling_core_instances() {
        let ws = tempfile::tempdir().unwrap();
        let data_a = tempfile::tempdir().unwrap();
        let data_b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".agents")).unwrap();
        let hooks_path = ws.path().join(".agents/hooks.json");
        std::fs::write(
            &hooks_path,
            r#"{"user-custom":{"enabled":true,"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"./guard.sh"}]}]},"legacy-unknown":{"enabled":true}}"#,
        )
        .unwrap();

        let reg_a = session_hook_registration(
            data_a.path(),
            Some("http://127.0.0.1:25808"),
            ws.path(),
            Path::new("/core-a/aioncore"),
            "conv-same-id",
        );
        let reg_b = session_hook_registration(
            data_b.path(),
            Some("http://127.0.0.1:25809"),
            ws.path(),
            Path::new("/core-b/aioncore"),
            "conv-same-id",
        );
        assert_ne!(reg_a.owner.entry_key(), reg_b.owner.entry_key());

        reg_a.upsert().unwrap();
        reg_b.upsert().unwrap();

        // Core B switches to ACP or exits -> removes ONLY reg_b.
        assert!(reg_b.remove().unwrap());
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(v.get("user-custom").is_some(), "user hook must be preserved");
        assert!(v.get("legacy-unknown").is_some(), "unknown hook must be preserved");
        assert!(
            v.get(reg_a.owner.entry_key()).is_some(),
            "sibling Core A hook must be preserved"
        );
        assert!(v.get(reg_b.owner.entry_key()).is_none(), "Core B hook must be removed");
    }

    #[test]
    fn removing_sole_owned_hook_cleans_file_and_absent_is_noop() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let reg = session_hook_registration(
            data.path(),
            Some("http://127.0.0.1:25808"),
            ws.path(),
            Path::new("/opt/aionui/aioncore"),
            "conv-sole",
        );
        assert!(!reg.remove().unwrap());
        assert!(!ws.path().join(".agents/hooks.json").exists());

        reg.upsert().unwrap();
        assert!(ws.path().join(".agents/hooks.json").exists());

        assert!(reg.remove().unwrap());
        assert!(!ws.path().join(".agents/hooks.json").exists());
    }
}
