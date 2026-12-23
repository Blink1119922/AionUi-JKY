//! Background discovery for built-in, direct CLIs. One sequential worker per CLI.
use crate::{
    cli_probe,
    registry::{AgentRegistry, CatalogSource},
    session_agent::catalog_partial_from_caps,
};
use aionui_process::Spawner;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::fs;

const INTERVAL: Duration = Duration::from_secs(600);

#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    path: PathBuf,
    version: String,
}

async fn load(file: &Path) -> Option<Record> {
    let record: Record = serde_json::from_slice(&fs::read(file).await.ok()?).ok()?;
    (!record.path.as_os_str().is_empty() && !record.version.trim().is_empty()).then_some(record)
}

async fn save(file: &Path, record: &Record) -> std::io::Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = async {
        fs::write(&tmp, serde_json::to_vec(record)?).await?;
        fs::rename(&tmp, file).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(tmp).await;
    }
    result
}

struct Observation {
    record: Record,
    size: u64,
    modified: SystemTime,
}

// Cache the version separately from the successful publication. A failed
// catalog read must retry even when the binary hasn't changed.
async fn check(
    file: &Path,
    last: &mut Option<Observation>,
    path: PathBuf,
    version: impl Future<Output = Option<String>>,
    publish: impl Future<Output = bool>,
) -> bool {
    let Ok(meta) = fs::metadata(&path).await else {
        *last = None;
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let size = meta.len();
    if !last
        .as_ref()
        .is_some_and(|o| o.record.path == path && o.size == size && o.modified == modified)
    {
        let Some(version) = version.await else {
            return false;
        };
        *last = Some(Observation {
            record: Record { path, version },
            size,
            modified,
        });
    }
    let Some(observed) = last else {
        return false;
    };
    let record = &observed.record;
    if let Some(old) = load(file).await
        && old.version == record.version
    {
        if old.path == record.path {
            return true;
        }
    } else if !publish.await {
        return false;
    }
    save(file, record).await.is_ok()
}

// The direct-CLI projection allows null currentValue and is not necessarily
// decodable as an ACP SessionConfigOption. Merge against the latest row in
// the serialized consumer, after the model watermark has been checked.
pub(crate) fn retain_settings(
    incoming: &mut aionui_api_types::AgentHandshake,
    current: &aionui_api_types::AgentHandshake,
) {
    use serde_json::Value;
    let previous = current
        .available_models
        .as_ref()
        .and_then(|models| models.get("current_model_id"))
        .and_then(Value::as_str);
    if let (Some(models), Some(id)) = (incoming.available_models.as_mut(), previous) {
        models["current_model_id"] = Value::from(id);
    }
    let Some(options) = incoming.config_options.as_mut().and_then(Value::as_array_mut) else {
        return;
    };
    if let Some(id) = previous
        && let Some(model) = options.iter_mut().find(|o| o["id"] == "model")
    {
        model["currentValue"] = Value::from(id);
    }
    let Some(old) = current.config_options.as_ref() else {
        return;
    };
    if let Some(entries) = old
        .get("config_options")
        .or_else(|| old.get("configOptions"))
        .unwrap_or(old)
        .as_array()
    {
        options.extend(
            entries
                .iter()
                .filter(|entry| {
                    !matches!(entry["id"].as_str(), Some("model" | "models" | "reasoning_effort"))
                        && entry["category"] != "model"
                })
                .cloned(),
        );
    }
}

impl AgentRegistry {
    pub fn start_model_refresh(self: &Arc<Self>, spawner: Arc<dyn Spawner>, data_dir: &Path) {
        for backend in ["codex", "claude", "antigravity"] {
            let registry = self.clone();
            let spawner = spawner.clone();
            let file = data_dir.join(format!("model-catalog-{backend}.json"));
            tokio::spawn(async move {
                let mut last = None;
                let mut retry = Duration::from_secs(30);
                loop {
                    let ok = registry.refresh_models(&spawner, backend, &file, &mut last).await;
                    let delay = if ok {
                        retry = Duration::from_secs(30);
                        INTERVAL
                    } else {
                        tracing::debug!(backend, ?retry, "model catalog refresh deferred");
                        let delay = retry;
                        retry = (retry * 2).min(INTERVAL);
                        delay
                    };
                    tokio::time::sleep(delay).await;
                }
            });
        }
    }

    async fn refresh_models(
        &self,
        spawner: &Arc<dyn Spawner>,
        backend: &str,
        file: &Path,
        last: &mut Option<Observation>,
    ) -> bool {
        let Some(meta) = self.find_builtin_by_backend(backend).await.filter(|m| m.enabled) else {
            return true;
        };
        let Some(path) = cli_probe::command_name(&meta).and_then(aionui_runtime::resolve_command_path) else {
            *last = None;
            return true;
        };
        check(
            file,
            last,
            path.clone(),
            async {
                cli_probe::validate_version_with_timeout(&path, cli_probe::CLI_VERSION_RECHECK_TIMEOUT)
                    .await
                    .ok()?
                    .reported_version
            },
            async {
                let source = CatalogSource::unscoped();
                let mut env: Vec<_> = meta
                    .env
                    .into_iter()
                    .map(|entry| aionui_common::EnvVar {
                        name: entry.name,
                        value: entry.value,
                    })
                    .collect();
                if backend == "claude" {
                    env.extend(
                        crate::cc_switch::read_claude_provider_env()
                            .into_iter()
                            .map(|(name, value)| aionui_common::EnvVar { name, value }),
                    );
                } else if backend == "antigravity" {
                    aionui_session::prepare_antigravity_spawn_env(&mut env, None);
                }
                let Some(available_models) = aionui_session::probe_cli_models(spawner, backend, &path, &env).await
                else {
                    return false;
                };
                let caps = aionui_session::Capabilities {
                    available_models,
                    ..Default::default()
                };
                let Some(partial) = catalog_partial_from_caps(&caps) else {
                    return false;
                };
                if !self.catalog_sender().publish_models(meta.id, partial, source).await {
                    return false;
                }
                if backend == "antigravity" {
                    aionui_session::store_antigravity_models(&caps.available_models);
                }
                true
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn model_probe_retries_after_newer_modes_only_write() {
        use crate::registry::{CatalogSyncMessage, next_catalog_source_epoch};
        use aionui_db::{SqliteAgentMetadataRepository, init_database_memory};
        use aionui_session::{Capabilities, ModeInfo, ModelInfo};

        let db = init_database_memory().await.unwrap();
        let reg = AgentRegistry::new(Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())));
        reg.hydrate().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sender = reg.catalog_sender();
        for backend in ["codex", "claude", "antigravity"] {
            let id = reg.find_builtin_by_backend(backend).await.unwrap().id;
            let file = dir.path().join(format!("{backend}.json"));
            let cli = dir.path().join(backend);
            std::fs::write(&cli, "B").unwrap();
            save(
                &file,
                &Record {
                    path: cli.clone(),
                    version: "A".into(),
                },
            )
            .await
            .unwrap();
            let probe = catalog_partial_from_caps(&Capabilities {
                available_models: vec![ModelInfo {
                    id: "new".into(),
                    name: "New".into(),
                    description: None,
                    reasoning_efforts: if backend == "antigravity" {
                        vec![]
                    } else {
                        vec!["high".into()]
                    },
                }],
                ..Default::default()
            })
            .unwrap();
            assert!(probe.available_models.is_some() && probe.config_options.is_some());
            let stale = CatalogSource::unscoped();
            let modes = catalog_partial_from_caps(&Capabilities {
                available_modes: vec![ModeInfo {
                    id: "plan".into(),
                    name: "Plan".into(),
                    description: None,
                }],
                current_mode: Some("plan".into()),
                ..Default::default()
            })
            .unwrap();
            assert!(modes.available_models.is_none());
            reg.process_catalog_message(CatalogSyncMessage {
                persisted: None,
                user_id: "system_default_user".into(),
                agent_metadata_id: id.clone(),
                handshake: modes,
                source: CatalogSource::session(Some("chat".into()), next_catalog_source_epoch(), Arc::new(|| false)),
            })
            .await
            .unwrap();
            let before = reg.get(&id).await.unwrap().handshake;
            let mut last = None;
            let mut acknowledged = None;
            let ok = check(&file, &mut last, cli.clone(), async { Some("B".into()) }, async {
                let result = sender.publish_models(id.clone(), probe.clone(), stale).await;
                acknowledged = Some(result);
                result
            })
            .await;
            assert_eq!(acknowledged, Some(false));
            assert!(!ok);
            assert_eq!(load(&file).await.unwrap().version, "A");
            let after = reg.get(&id).await.unwrap().handshake;
            assert_eq!(after.available_models, before.available_models);
            assert_eq!(after.config_options, before.config_options);

            assert!(
                check(
                    &file,
                    &mut last,
                    cli,
                    async { panic!("cached version") },
                    sender.publish_models(id.clone(), probe, CatalogSource::unscoped())
                )
                .await
            );
            assert_eq!(load(&file).await.unwrap().version, "B");
            let saved = reg.get(&id).await.unwrap().handshake;
            assert_eq!(saved.available_models.unwrap()["available_models"][0]["id"], "new");
            let options = saved.config_options.unwrap();
            let options = options.as_array().unwrap();
            assert!(options.iter().any(|o| o["id"] == "mode" && o["currentValue"] == "plan"));
            assert!(
                options
                    .iter()
                    .any(|o| o["id"] == "model" && o["options"][0]["value"] == "new")
            );
            if backend != "antigravity" {
                assert!(
                    options
                        .iter()
                        .any(|o| o["id"] == "reasoning_effort" && o["options"][0]["value"] == "high")
                );
            }
        }
    }

    #[tokio::test]
    async fn fake_cli_upgrade_preserves_old_catalog_until_nonempty_success() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("models.json");
        let cli = dir.path().join(if cfg!(windows) { "fake-agy.cmd" } else { "fake-agy" });
        let spawner: Arc<dyn Spawner> = Arc::new(aionui_process::RealSpawner::new(
            Arc::new(aionui_process::FileRegistryStore::new(dir.path())),
            uuid::Uuid::now_v7(),
            "test-machine",
        ));
        let mut last = None;
        let mut published = String::new();
        for (version, output, expected, ok) in [
            ("A", "old", "old", true),
            ("A", "ignored", "old", true),
            ("B", "", "old", false),
            ("B", "new", "new", true),
        ] {
            #[cfg(windows)]
            let script = format!("@echo off\r\nif \"%1\"==\"--version\" (echo {version}) else (echo.{output})\r\n");
            #[cfg(unix)]
            let script = format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo {version}; else echo {output}; fi\n");
            std::fs::write(&cli, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let success = check(
                &file,
                &mut last,
                cli.clone(),
                async {
                    cli_probe::validate_version_with_timeout(&cli, Duration::from_secs(10))
                        .await
                        .ok()?
                        .reported_version
                },
                async {
                    let Some(rows) = aionui_session::probe_cli_models(&spawner, "antigravity", &cli, &[]).await else {
                        return false;
                    };
                    published = rows[0].id.clone();
                    true
                },
            )
            .await;
            assert_eq!(success, ok);
            assert_eq!(published, expected);
        }
    }

    #[tokio::test]
    async fn version_change_only_and_failed_refresh_retries() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("codex.json");
        let cli = dir.path().join("cli");
        std::fs::write(&cli, "a").unwrap();
        let versions = Cell::new(0);
        let calls = Cell::new(0);
        let mut last = None;
        for (binary, version, success, expected) in [
            ("a", "A", true, (1, 1)),
            ("a", "A", true, (1, 1)),
            ("aa", "A", true, (2, 1)),
            ("bbb", "B", false, (3, 2)),
            ("bbb", "B", true, (3, 3)),
            ("bbb", "B", true, (3, 3)),
        ] {
            if std::fs::read_to_string(&cli).unwrap() != binary {
                std::fs::write(&cli, binary).unwrap();
            }
            let ok = check(
                &file,
                &mut last,
                cli.clone(),
                async {
                    versions.set(versions.get() + 1);
                    Some(version.to_owned())
                },
                async {
                    calls.set(calls.get() + 1);
                    success
                },
            )
            .await;
            assert_eq!(ok, success);
            assert_eq!((versions.get(), calls.get()), expected);
            assert_eq!(load(&file).await.unwrap().version, if success { version } else { "A" });
        }
        std::fs::write(&file, "{").unwrap();
        assert!(
            check(&file, &mut last, cli, async { panic!() }, async {
                calls.set(calls.get() + 1);
                true
            })
            .await
        );
        assert_eq!(calls.get(), 4);
    }
}
