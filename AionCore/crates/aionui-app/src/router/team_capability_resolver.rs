use std::sync::Arc;

use aionui_common::{CapabilityOrigin, McpTransportCapabilities, ResolvedBackendCapabilities};
use aionui_db::{IAgentMetadataRepository, resolve_agent_binding_from_rows};
use aionui_team::{TeamError, TeamToolCapabilityPort};

pub(crate) struct TeamCapabilityResolver {
    repo: Arc<dyn IAgentMetadataRepository>,
    spawner: Option<Arc<dyn aionui_process::Spawner>>,
}

impl TeamCapabilityResolver {
    #[cfg(test)]
    pub(crate) fn new(repo: Arc<dyn IAgentMetadataRepository>) -> Self {
        Self { repo, spawner: None }
    }

    pub(crate) fn new_with_spawner(
        repo: Arc<dyn IAgentMetadataRepository>,
        spawner: Arc<dyn aionui_process::Spawner>,
    ) -> Self {
        Self {
            repo,
            spawner: Some(spawner),
        }
    }

    /// Resolve Antigravity's effective runtime transport (`AgyAcp` vs `DirectCli`)
    /// through the shared `resolve_antigravity_transport` authority (`R5`),
    /// honouring persisted `command_override`, `< 1.5.1`, probe failure, and
    /// `AIONUI_ANTIGRAVITY_LEGACY_CLI`.
    pub(crate) async fn resolve_antigravity_transport_for_user(
        &self,
        user_id: &str,
        agent_id: Option<&str>,
    ) -> Result<aionui_session::AntigravityTransport, TeamError> {
        let Some(spawner) = self.spawner.as_ref() else {
            return Ok(aionui_session::current_antigravity_transport_sync());
        };
        let rows = self.repo.list_all_for_user(user_id).await?;
        let cli_program = aionui_ai_agent::resolve_antigravity_cli_program_from_rows(&rows, agent_id);
        let (transport, _) =
            aionui_session::resolve_antigravity_transport(spawner, cli_program.as_deref(), "team-capability-resolver")
                .await;
        Ok(transport)
    }
}

fn bool_field(value: &serde_json::Value, key: &str) -> bool {
    value.get(key).and_then(serde_json::Value::as_bool) == Some(true)
}

fn explicit_false(value: &serde_json::Value, path: &[&str]) -> bool {
    let mut cursor = value;
    for key in path {
        let Some(next) = cursor.get(*key) else {
            return false;
        };
        cursor = next;
    }
    cursor.as_bool() == Some(false)
}

fn resolve_acp_handshake(capabilities: Option<&serde_json::Value>) -> ResolvedBackendCapabilities {
    let Some(capabilities) = capabilities else {
        return ResolvedBackendCapabilities {
            cli_fallback: true,
            ..Default::default()
        };
    };
    let mcp = capabilities
        .get("mcp_capabilities")
        .or_else(|| capabilities.get("mcpCapabilities"))
        .or_else(|| capabilities.get("mcp"));
    let streamable_http = mcp.is_some_and(|mcp| bool_field(mcp, "http"));
    let sse = mcp.is_some_and(|mcp| bool_field(mcp, "sse"));
    let cli_fallback = ![
        &["shell"][..],
        &["cli"][..],
        &["supports_shell"][..],
        &["supportsShell"][..],
        &["supports_cli"][..],
        &["supportsCli"][..],
        &["execution", "shell"][..],
        &["execution", "cli"][..],
    ]
    .iter()
    .any(|path| explicit_false(capabilities, path));
    ResolvedBackendCapabilities {
        // ACP's stdio support is conservatively inferred only when at least one
        // optional MCP transport was positively advertised, preserving the
        // existing live-probed compatibility heuristic.
        mcp: McpTransportCapabilities {
            stdio: streamable_http || sse,
            sse,
            streamable_http,
        },
        cli_fallback,
        origin: CapabilityOrigin::AcpHandshake,
    }
}

#[async_trait::async_trait]
impl TeamToolCapabilityPort for TeamCapabilityResolver {
    async fn resolve(
        &self,
        user_id: &str,
        backend: &str,
        agent_id: Option<&str>,
    ) -> Result<ResolvedBackendCapabilities, TeamError> {
        if backend == "antigravity" {
            let transport = self.resolve_antigravity_transport_for_user(user_id, agent_id).await?;
            return Ok(aionui_session::antigravity_resolved_backend_capabilities(transport));
        }

        if let Some(descriptor) = aionui_session::backend_capability_descriptor(backend) {
            return Ok(descriptor.resolved());
        }

        let rows = self.repo.list_all_for_user(user_id).await?;
        let selected_id = agent_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| resolve_agent_binding_from_rows(&rows, backend).map(|binding| binding.agent_id));
        let Some(row) = selected_id.and_then(|id| rows.into_iter().find(|row| row.id == id)) else {
            return Ok(ResolvedBackendCapabilities {
                cli_fallback: true,
                ..Default::default()
            });
        };
        let Some(raw) = row
            .agent_capabilities
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(ResolvedBackendCapabilities {
                cli_fallback: true,
                ..Default::default()
            });
        };
        let capabilities = match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(capabilities) => capabilities,
            Err(error) => {
                tracing::warn!(
                    backend,
                    agent_id = %row.id,
                    error = %error,
                    "ignoring malformed persisted backend capability snapshot"
                );
                return Ok(ResolvedBackendCapabilities {
                    cli_fallback: true,
                    ..Default::default()
                });
            }
        };
        Ok(resolve_acp_handshake(Some(&capabilities)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_db::{SqliteAgentMetadataRepository, init_database_memory};

    // The transport probe changes the process-wide legacy CLI override. Keep
    // all three database snapshots on the same transport while comparing them.
    static LEGACY_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn direct_matrix(snapshot: Option<&str>) -> Vec<ResolvedBackendCapabilities> {
        let db = init_database_memory().await.unwrap();
        if let Some(snapshot) = snapshot {
            for id in ["2d23ff1c", "8e1acf31", "a9f3c21e"] {
                sqlx::query("UPDATE agent_metadata SET agent_capabilities = ? WHERE agent_id = ?")
                    .bind(snapshot)
                    .bind(id)
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
        }
        let resolver = TeamCapabilityResolver::new(Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())));
        let mut resolved = Vec::new();
        for descriptor in aionui_session::backend_capability_descriptors()
            .iter()
            .filter(|descriptor| descriptor.origin == CapabilityOrigin::DirectDescriptor)
        {
            let capabilities = resolver
                .resolve("system_default_user", descriptor.backend_id, None)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "registered direct backend {} did not resolve its constructed capabilities: {error}",
                        descriptor.backend_id
                    )
                });
            assert_eq!(
                capabilities,
                aionui_session::backend_capability_descriptor(descriptor.backend_id)
                    .unwrap()
                    .resolved(),
                "registered direct backend {} bypassed its constructed descriptor",
                descriptor.backend_id
            );
            resolved.push(capabilities);
        }
        resolved
    }

    #[tokio::test]
    async fn direct_capabilities_are_identical_for_fresh_and_historical_databases() {
        let _env_guard = LEGACY_ENV_LOCK.lock().await;
        let fresh = direct_matrix(None).await;
        let historical_true = direct_matrix(Some(r#"{"mcp_capabilities":{"http":true,"sse":true}}"#)).await;
        let historical_false = direct_matrix(Some(r#"{"mcp_capabilities":{}}"#)).await;

        assert_eq!(fresh, historical_true);
        assert_eq!(fresh, historical_false);
        assert!(
            fresh
                .iter()
                .all(|caps| caps.origin == CapabilityOrigin::DirectDescriptor)
        );
    }

    #[test]
    fn acp_resolution_preserves_positive_unknown_and_explicit_no_shell_cases() {
        let positive = serde_json::json!({"mcp_capabilities": {"http": true, "sse": false}});
        let positive = resolve_acp_handshake(Some(&positive));
        assert_eq!(positive.origin, CapabilityOrigin::AcpHandshake);
        assert!(positive.mcp.stdio);

        let unknown = resolve_acp_handshake(None);
        assert_eq!(unknown.origin, CapabilityOrigin::Unknown);
        assert!(unknown.cli_fallback);

        let no_shell = serde_json::json!({"mcp_capabilities": {}, "execution": {"shell": false}});
        let no_shell = resolve_acp_handshake(Some(&no_shell));
        assert_eq!(no_shell.origin, CapabilityOrigin::AcpHandshake);
        assert!(!no_shell.mcp.stdio);
        assert!(!no_shell.cli_fallback);
    }

    #[tokio::test]
    async fn antigravity_team_capability_resolver_shares_runtime_transport_probe() {
        use std::path::PathBuf;
        use std::sync::Mutex;

        let _env_guard = LEGACY_ENV_LOCK.lock().await;

        struct ScopedLegacyEnv(Option<String>);
        impl ScopedLegacyEnv {
            fn set(value: Option<&str>) -> Self {
                let prev = std::env::var("AIONUI_ANTIGRAVITY_LEGACY_CLI").ok();
                match value {
                    Some(v) => unsafe { std::env::set_var("AIONUI_ANTIGRAVITY_LEGACY_CLI", v) },
                    None => unsafe { std::env::remove_var("AIONUI_ANTIGRAVITY_LEGACY_CLI") },
                }
                Self(prev)
            }
        }
        impl Drop for ScopedLegacyEnv {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => unsafe { std::env::set_var("AIONUI_ANTIGRAVITY_LEGACY_CLI", v) },
                    None => unsafe { std::env::remove_var("AIONUI_ANTIGRAVITY_LEGACY_CLI") },
                }
            }
        }

        #[derive(Clone)]
        enum ProbeReply {
            Version(String),
            Fail,
        }

        struct FakeSpawner {
            reply: Arc<Mutex<ProbeReply>>,
            observed_programs: Arc<Mutex<Vec<PathBuf>>>,
        }

        #[async_trait::async_trait]
        impl aionui_process::Spawner for FakeSpawner {
            async fn spawn(
                &self,
                spec: aionui_common::CommandSpec,
                _extra_env: &[(String, String)],
                _opaque_owner_tag: &str,
            ) -> Result<Arc<aionui_process::ManagedProcess>, aionui_process::ProcessError> {
                self.observed_programs.lock().unwrap().push(spec.command.clone());
                let reply = self.reply.lock().unwrap().clone();
                match reply {
                    ProbeReply::Fail => Err(aionui_process::ProcessError::internal("probe failed")),
                    ProbeReply::Version(line) => {
                        #[cfg(windows)]
                        let echo_spec = aionui_common::CommandSpec {
                            command: PathBuf::from("cmd.exe"),
                            args: vec!["/C".into(), format!("echo {line}")],
                            env: Vec::new(),
                            cwd: None,
                        };
                        #[cfg(not(windows))]
                        let echo_spec = aionui_common::CommandSpec {
                            command: PathBuf::from("/bin/sh"),
                            args: vec!["-c".into(), format!("printf '%s\\n' '{line}'")],
                            env: Vec::new(),
                            cwd: None,
                        };
                        let proc = aionui_process::ManagedProcess::spawn(echo_spec, &[]).await?;
                        Ok(Arc::new(proc))
                    }
                }
            }
        }

        let _clean_env = ScopedLegacyEnv::set(None);
        let db = init_database_memory().await.unwrap();
        let custom_agy_path = "/opt/custom/bin/agy-team-test";
        sqlx::query("UPDATE agent_metadata SET command_override = ? WHERE backend = 'antigravity'")
            .bind(custom_agy_path)
            .execute(db.pool())
            .await
            .unwrap();

        let reply = Arc::new(Mutex::new(ProbeReply::Version("agy 1.5.8".into())));
        let observed_programs = Arc::new(Mutex::new(Vec::new()));
        let spawner: Arc<dyn aionui_process::Spawner> = Arc::new(FakeSpawner {
            reply: reply.clone(),
            observed_programs: observed_programs.clone(),
        });
        let resolver = TeamCapabilityResolver::new_with_spawner(
            Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())),
            spawner,
        );

        let caps_acp = resolver
            .resolve("system_default_user", "antigravity", None)
            .await
            .unwrap();
        assert_eq!(caps_acp.mcp.stdio, aionui_session::antigravity_team_mcp_enabled());
        assert!(caps_acp.cli_fallback);
        assert_eq!(observed_programs.lock().unwrap().len(), 1);

        // 1) >= 1.5.1 + custom command_override -> AgyAcp, and repeated calls hit single-flight cache!
        let transport_acp = resolver
            .resolve_antigravity_transport_for_user("system_default_user", None)
            .await
            .unwrap();
        assert_eq!(transport_acp, aionui_session::AntigravityTransport::AgyAcp);
        let transport_cached = resolver
            .resolve_antigravity_transport_for_user("system_default_user", None)
            .await
            .unwrap();
        assert_eq!(transport_cached, aionui_session::AntigravityTransport::AgyAcp);
        assert_eq!(
            observed_programs.lock().unwrap().len(),
            1,
            "second transport resolution for same command_override must hit cache"
        );
        assert_eq!(
            observed_programs.lock().unwrap().last().and_then(|p| p.to_str()),
            Some(custom_agy_path)
        );

        // 2) < 1.5.1 on an older binary path -> DirectCli.
        sqlx::query("UPDATE agent_metadata SET command_override = ? WHERE backend = 'antigravity'")
            .bind("/opt/custom/bin/agy-team-150")
            .execute(db.pool())
            .await
            .unwrap();
        *reply.lock().unwrap() = ProbeReply::Version("1.5.0".into());
        assert_eq!(
            resolver
                .resolve_antigravity_transport_for_user("system_default_user", None)
                .await
                .unwrap(),
            aionui_session::AntigravityTransport::DirectCli
        );

        // 3) Probe failure on broken binary path -> DirectCli.
        sqlx::query("UPDATE agent_metadata SET command_override = ? WHERE backend = 'antigravity'")
            .bind("/opt/custom/bin/agy-team-broken")
            .execute(db.pool())
            .await
            .unwrap();
        *reply.lock().unwrap() = ProbeReply::Fail;
        assert_eq!(
            resolver
                .resolve_antigravity_transport_for_user("system_default_user", None)
                .await
                .unwrap(),
            aionui_session::AntigravityTransport::DirectCli
        );

        // 4) AIONUI_ANTIGRAVITY_LEGACY_CLI=1 even on cached 1.5.8 binary -> DirectCli immediately!
        sqlx::query("UPDATE agent_metadata SET command_override = ? WHERE backend = 'antigravity'")
            .bind(custom_agy_path)
            .execute(db.pool())
            .await
            .unwrap();
        *reply.lock().unwrap() = ProbeReply::Version("agy 1.5.8".into());
        let _legacy_on = ScopedLegacyEnv::set(Some("1"));
        assert_eq!(
            resolver
                .resolve_antigravity_transport_for_user("system_default_user", None)
                .await
                .unwrap(),
            aionui_session::AntigravityTransport::DirectCli
        );

        db.close().await;
    }
}
