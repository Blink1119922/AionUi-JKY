//! Factory branch for Antigravity (`agy` CLI) sessions.
//!
//! Keeps `AgentType::Antigravity` (`conversations.type = 'antigravity'`) intact while
//! selecting the best transport for the installed `agy` binary:
//! - `agy >= 1.5.1` (default): native `agy acp` stdio server via `AcpConnection`,
//!   delivering JSON-RPC `session/request_permission` approvals (zero `.agents/hooks.json`
//!   workspace writes), `session/resume` without history replay, `thought_level`,
//!   multimodal image blocks, and mid-turn `session/prompt` steering.
//! - `agy < 1.5.1`, probe failure, or `AIONUI_ANTIGRAVITY_LEGACY_CLI=1`: falls back
//!   cleanly to the direct-CLI `AntigravityConnection` (`agy -p --output-format stream-json`)
//!   with ownership-scoped `.agents/hooks.json` registration (`R7`).

use std::path::Path;
use std::sync::Arc;

use crate::agent_task::AgentInstance;
use crate::error::AgentError;
use crate::factory::AgentFactoryDeps;
use crate::factory::context::FactoryContext;
use crate::session_context::AntigravitySessionBuildContext;

/// Pure version-gate predicate delegating to [`aionui_session::resolve_antigravity_transport_from_version`].
#[cfg(test)]
fn should_use_agy_acp(legacy_override: Option<&str>, reported_version: Option<&str>) -> bool {
    aionui_session::resolve_antigravity_transport_from_version(legacy_override, reported_version).is_acp()
}

/// The mode id that means "run without asking" for this agent.
///
/// A SENTINEL, not one of agy's modes: agy has no full-auto mode (all three of
/// its modes behave identically on permissions — only
/// `--dangerously-skip-permissions` decides). Callers that mean "unattended"
/// — a teammate via `session_mode_for_backend`, a scheduled run via
/// `fallback_full_auto_mode` — arrive here carrying this value, the same way
/// every other agent expresses full auto. A user can also pick it deliberately
/// from the mode list.
///
/// Deriving this from where the session came from instead (team? cron?) would
/// need a new branch for every future caller; this needs none.
fn yolo_mode_id(catalog_yolo_id: Option<&str>) -> &str {
    catalog_yolo_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("yolo")
}

/// Whether this session runs without a human to answer permission prompts.
pub(crate) fn is_full_auto(session_mode: Option<&str>, yolo_id: &str) -> bool {
    session_mode.is_some_and(|m| m.eq_ignore_ascii_case(yolo_id))
}

pub(super) async fn build(
    deps: Arc<AgentFactoryDeps>,
    build_context: AntigravitySessionBuildContext,
    ctx: FactoryContext,
) -> Result<AgentInstance, AgentError> {
    let mut config = build_context.config;

    // Trust the catalog row over a client-supplied backend label, mirroring the
    // ACP factory: the frontend collapses row-scoped rows to a shared slot
    // string that downstream consumers would misread.
    let meta = crate::factory::acp::resolve_catalog_metadata(&deps.agent_registry, &config, &ctx.user_id).await?;
    if config.agent_id.is_some() || config.backend.is_none() {
        config.backend.clone_from(&meta.backend);
    }

    let resolved_mode =
        crate::session_agent::resolved_session_mode(&config, build_context.session_snapshot.as_ref(), &meta);
    let full_auto = is_full_auto(resolved_mode.as_deref(), yolo_mode_id(meta.yolo_id.as_deref()));

    let agy_program = crate::session_agent::resolve_session_cli_program("agy", &meta);
    let (transport, reported_version) = aionui_session::resolve_antigravity_transport(
        &deps.session_spawner,
        agy_program.as_deref(),
        &ctx.conversation_id,
    )
    .await;
    let use_acp = transport.is_acp();

    let hook_reg = crate::antigravity_hook::session_hook_registration(
        &deps.data_dir,
        deps.antigravity_hook_base_url.as_deref(),
        Path::new(&ctx.workspace),
        deps.backend_binary_path.as_path(),
        &ctx.conversation_id,
    );

    let (hook_env, antigravity_hook) = apply_session_hook_policy(
        &ctx.conversation_id,
        &ctx.workspace,
        use_acp,
        full_auto,
        deps.antigravity_hook_base_url.as_deref(),
        &deps.antigravity_hook_tokens,
        hook_reg,
    )?;

    let mut runtime_env = ctx.runtime_env.clone();
    runtime_env.extend(hook_env);

    let mut delivery = crate::factory::resolve_skill_delivery(
        deps.as_ref(),
        &ctx.user_id,
        &ctx.conversation_id,
        &config.skills,
        &meta,
    )
    .await;
    // agy has no prompt pipeline, so compose the rules block here and let the
    // backend prepend it to the first turn.
    delivery.injected_prefix = crate::factory::compose_injected_prefix_for(
        deps.as_ref(),
        &ctx.user_id,
        config.preset_context.as_deref(),
        &config.skills,
        &delivery.plan.mode,
    )
    .await;

    let instance = crate::session_agent::build_antigravity_instance_with_transport(
        crate::session_agent::SessionBuildInputs {
            conversation_id: ctx.conversation_id.clone(),
            user_id: ctx.user_id.clone(),
            workspace: ctx.workspace.clone(),
            config: &config,
            metadata: &meta,
            skill_delivery: delivery,
            session_snapshot: build_context.session_snapshot.as_ref(),
            backend_session_id: build_context.session_id.clone(),
            anchor_ticket: build_context.anchor_ticket,
            mcp_server_repo: deps.mcp_server_repo.as_ref(),
            dynamic_mcp_server: ctx.team_mcp_provider(&deps.team_seats, config.team_mcp_stdio_config.as_ref(), false),
            runtime_env: &runtime_env,
            broadcaster: deps.broadcaster.clone(),
            // Keyed by the resolved catalog row so discovered models/modes
            // refresh the `/api/agents` picker.
            catalog_writeback: Some((meta.id.clone(), deps.agent_registry.catalog_sender())),
            // Persists the resume anchor + observed mode/model from the pump.
            acp_session_repo: Some(deps.acp_agent_service.repo()),
            prompt_dump_dir: None,
            permission_hook_body: None,
            antigravity_hook,
        },
        deps.session_spawner.clone(),
        use_acp,
        full_auto,
    )
    .await?;

    tracing::info!(
        conversation_id = %ctx.conversation_id,
        transport = if use_acp { "agy-acp" } else { "direct-cli" },
        reported_version = reported_version.as_deref().unwrap_or("unknown"),
        "antigravity: routing conversation through SessionAgentTask"
    );
    Ok(instance)
}

/// Apply `factory::antigravity`'s ownership-scoped `.agents/hooks.json` policy (`R7`).
#[allow(clippy::type_complexity)]
fn apply_session_hook_policy(
    conversation_id: &str,
    workspace: &str,
    use_acp: bool,
    full_auto: bool,
    hook_base_url: Option<&str>,
    hook_tokens: &crate::antigravity_hook::HookTokenRegistry,
    hook_reg: aionui_api_types::AntigravityHookRegistration,
) -> Result<
    (
        Vec<(String, String)>,
        Option<aionui_api_types::AntigravityHookRegistration>,
    ),
    AgentError,
> {
    if use_acp {
        // Closed-loop R7: NEVER blindly delete `<workspace>/.agents/hooks.json`!
        // Remove ONLY handler nodes proven to belong to THIS `(instance_id, conversation_id)`
        // owner (e.g. if this conversation previously ran in legacy CLI mode), leaving
        // user hooks, sibling Core instances, and other conversations untouched.
        if let Err(e) = hook_reg.remove_all_owned() {
            tracing::warn!(
                conversation_id = %conversation_id,
                workspace = %workspace,
                error = %e,
                "antigravity-acp: could not clean up owned legacy hook entry"
            );
        }
        hook_tokens.revoke(conversation_id);
        let env = vec![(
            aionui_api_types::AntigravityHookConfig::ENV_TRANSPORT.to_owned(),
            "acp".to_owned(),
        )];
        Ok((env, None))
    } else {
        match hook_base_url {
            Some(base_url) => {
                if full_auto {
                    tracing::info!(
                        conversation_id = %conversation_id,
                        "antigravity: full-auto mode — tools execute without per-call approval"
                    );
                    let _ = hook_reg.remove_all_owned();
                } else {
                    hook_reg.upsert().map_err(|e| {
                        AgentError::internal(format!(
                            "antigravity: could not register the permission hook in {workspace}: {e}"
                        ))
                    })?;
                }
                // Mint the callback token + owner-tag env in BOTH legacy branches so a
                // runtime switch out of `yolo` (`sync_permission_hook`) already carries
                // valid callback credentials and owner tag on subsequent turns.
                let token = hook_tokens.issue(conversation_id);
                let env = vec![
                    (
                        aionui_api_types::AntigravityHookConfig::ENV_BASE_URL.to_owned(),
                        base_url.to_owned(),
                    ),
                    (aionui_api_types::AntigravityHookConfig::ENV_TOKEN.to_owned(), token),
                    (
                        aionui_api_types::AntigravityHookConfig::ENV_CONVERSATION_ID.to_owned(),
                        conversation_id.to_owned(),
                    ),
                    (
                        aionui_api_types::AntigravityHookConfig::ENV_OWNER_TAG.to_owned(),
                        hook_reg.owner.owner_tag().to_owned(),
                    ),
                    (
                        aionui_api_types::AntigravityHookConfig::ENV_GENERATION.to_owned(),
                        hook_reg.generation_id().to_owned(),
                    ),
                ];
                Ok((env, Some(hook_reg)))
            }
            None => {
                let _ = hook_reg.remove_all_owned();
                hook_tokens.revoke(conversation_id);
                if !full_auto {
                    return Err(AgentError::internal(
                        "antigravity: permission hook callback address is not configured; refusing to run non-yolo legacy session unattended",
                    ));
                }
                tracing::info!(
                    conversation_id = %conversation_id,
                    "antigravity: full-auto legacy session running without hook callback address"
                );
                Ok((Vec::new(), None))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_session_hook_policy, is_full_auto, should_use_agy_acp, yolo_mode_id};

    #[test]
    fn the_catalog_sentinel_turns_off_the_approval_hook() {
        // How a teammate and a scheduled run both arrive: their full-auto mode id.
        assert!(is_full_auto(Some("yolo"), yolo_mode_id(Some("yolo"))));
    }

    #[test]
    fn agys_real_modes_keep_their_approval_prompts() {
        // Measured on 1.1.9: none of these is full auto — `accept-edits` only
        // auto-approves file edits, `plan` is research-only, and all three are
        // refused the "command" permission without the flag.
        for mode in ["default", "accept-edits", "plan"] {
            assert!(!is_full_auto(Some(mode), yolo_mode_id(Some("yolo"))), "mode={mode}");
        }
        assert!(!is_full_auto(None, yolo_mode_id(Some("yolo"))));
    }

    #[test]
    fn a_catalog_without_a_yolo_id_still_recognises_the_sentinel() {
        // An older row (or a hand-edited one) must not silently lose full auto.
        assert!(is_full_auto(Some("yolo"), yolo_mode_id(None)));
        assert!(!is_full_auto(Some("default"), yolo_mode_id(None)));
    }

    #[test]
    fn a_catalog_may_rename_the_sentinel() {
        // The id is data, not a constant: honour whatever the row declares.
        assert!(is_full_auto(Some("full-access"), yolo_mode_id(Some("full-access"))));
        assert!(!is_full_auto(Some("yolo"), yolo_mode_id(Some("full-access"))));
    }

    #[test]
    fn agy_acp_version_gate_requires_1_5_1_and_honours_legacy_override() {
        assert!(should_use_agy_acp(None, Some("agy 1.5.8")));
        assert!(should_use_agy_acp(Some(""), Some("agy 1.5.1")));
        assert!(should_use_agy_acp(Some("0"), Some("1.6.0")));
        assert!(!should_use_agy_acp(None, Some("agy 1.5.0")));
        assert!(!should_use_agy_acp(None, Some("agy 1.1.15")));
        assert!(!should_use_agy_acp(None, None));
        for truthy in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(
                !should_use_agy_acp(Some(truthy), Some("agy 1.5.8")),
                "legacy override {truthy:?} must force direct-CLI fallback"
            );
        }
    }

    #[test]
    fn factory_hook_policy_preserves_user_and_sibling_instance_hooks_across_acp_and_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("shared-ws");
        let agents_dir = workspace.join(".agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let hooks_file = agents_dir.join("hooks.json");

        // Pre-populate a custom user hook in `<workspace>/.agents/hooks.json`.
        std::fs::write(
            &hooks_file,
            r#"{
  "version": 1,
  "hooks": {
    "PreToolUse": [
      { "matcher": "*", "hooks": [{ "type": "command", "command": "echo user-custom-audit" }] }
    ]
  }
}"#,
        )
        .unwrap();

        let data_a = dir.path().join("data-instance-a");
        let data_b = dir.path().join("data-instance-b");
        std::fs::create_dir_all(&data_a).unwrap();
        std::fs::create_dir_all(&data_b).unwrap();
        let bin_a = dir.path().join("aioncore-a");
        let bin_b = dir.path().join("aioncore-b");
        let ws_str = workspace.to_string_lossy().into_owned();

        let tokens_a = crate::antigravity_hook::HookTokenRegistry::new();
        let tokens_b = crate::antigravity_hook::HookTokenRegistry::new();

        // Instance A opens legacy non-yolo session `conv-shared`: adds its owned hook.
        let reg_a = crate::antigravity_hook::session_hook_registration(
            &data_a,
            Some("http://127.0.0.1:4101"),
            &workspace,
            &bin_a,
            "conv-shared",
        );
        let tag_a = reg_a.owner.owner_tag().to_owned();
        let (env_a, kept_a) = apply_session_hook_policy(
            "conv-shared",
            &ws_str,
            false,
            false,
            Some("http://127.0.0.1:4101"),
            &tokens_a,
            reg_a,
        )
        .unwrap();
        assert!(kept_a.is_some());
        assert!(
            env_a
                .iter()
                .any(|(k, v)| k == aionui_api_types::AntigravityHookConfig::ENV_OWNER_TAG && v == &tag_a)
        );

        // Sibling Instance B opens legacy non-yolo session with the SAME conversation id: adds its own entry.
        let reg_b = crate::antigravity_hook::session_hook_registration(
            &data_b,
            Some("http://127.0.0.1:4102"),
            &workspace,
            &bin_b,
            "conv-shared",
        );
        let tag_b = reg_b.owner.owner_tag().to_owned();
        assert_ne!(tag_a, tag_b);
        apply_session_hook_policy(
            "conv-shared",
            &ws_str,
            false,
            false,
            Some("http://127.0.0.1:4102"),
            &tokens_b,
            reg_b,
        )
        .unwrap();

        let body_both = std::fs::read_to_string(&hooks_file).unwrap();
        assert!(body_both.contains("user-custom-audit"));
        assert!(body_both.contains(&tag_a));
        assert!(body_both.contains(&tag_b));

        // Instance A upgrades to `agy acp` (`use_acp = true`): removes ONLY Instance A's entry,
        // keeping `hooks.json` intact with both the user hook and Instance B's live entry!
        let reg_a_acp = crate::antigravity_hook::session_hook_registration(
            &data_a,
            Some("http://127.0.0.1:4101"),
            &workspace,
            &bin_a,
            "conv-shared",
        );
        let (env_acp, kept_acp) = apply_session_hook_policy(
            "conv-shared",
            &ws_str,
            true,
            false,
            Some("http://127.0.0.1:4101"),
            &tokens_a,
            reg_a_acp,
        )
        .unwrap();
        assert_eq!(
            env_acp,
            vec![(
                aionui_api_types::AntigravityHookConfig::ENV_TRANSPORT.to_owned(),
                "acp".to_owned()
            )]
        );
        assert!(kept_acp.is_none());
        assert!(!tokens_a.verify("conv-shared", "anything"));

        let body_after_a_acp = std::fs::read_to_string(&hooks_file).unwrap();
        assert!(body_after_a_acp.contains("user-custom-audit"));
        assert!(!body_after_a_acp.contains(&tag_a));
        assert!(body_after_a_acp.contains(&tag_b));

        // Legacy non-yolo session without `hook_base_url` MUST fail closed (`🔴 #3`)
        // rather than running `--dangerously-skip-permissions` unattended!
        let reg_missing_url =
            crate::antigravity_hook::session_hook_registration(&data_b, None, &workspace, &bin_b, "conv-missing-url");
        let err = apply_session_hook_policy(
            "conv-missing-url",
            &ws_str,
            false,
            false,
            None,
            &tokens_b,
            reg_missing_url,
        )
        .expect_err("non-yolo legacy session without callback URL must fail closed");
        assert!(err.to_string().contains("not configured"));

        // Instance B switches to `full_auto = true`: removes Instance B's entry while STILL keeping user hook!
        let reg_b_yolo = crate::antigravity_hook::session_hook_registration(
            &data_b,
            Some("http://127.0.0.1:4102"),
            &workspace,
            &bin_b,
            "conv-shared",
        );
        apply_session_hook_policy(
            "conv-shared",
            &ws_str,
            false,
            true,
            Some("http://127.0.0.1:4102"),
            &tokens_b,
            reg_b_yolo,
        )
        .unwrap();

        let body_final = std::fs::read_to_string(&hooks_file).unwrap();
        assert!(hooks_file.exists(), "hooks.json with user hooks must NEVER be deleted");
        assert!(body_final.contains("user-custom-audit"));
        assert!(!body_final.contains(&tag_b));
    }
}
