use std::sync::Arc;

use aionui_api_types::AgentHandshake;
use aionui_db::{SqliteAgentMetadataRepository, init_database_memory};

use crate::manager::acp::config_option_catalog::extract_config_options_from_value;

use super::{AgentRegistry, SYSTEM_DEFAULT_USER_ID};

async fn registry() -> Arc<AgentRegistry> {
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone()));
    let reg = AgentRegistry::new(repo);
    reg.hydrate().await.unwrap();
    reg
}

#[tokio::test]
async fn apply_handshake_derives_catalogs_from_config_options_before_persisting() {
    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!({
                "config_options": [
                    {
                        "id": "modes",
                        "name": "Mode",
                        "type": "select",
                        "current_value": "build",
                        "options": [
                            {"value": "build", "name": "Build"},
                            {"value": "plan", "name": "Plan"}
                        ]
                    },
                    {
                        "id": "models",
                        "name": "Model",
                        "type": "select",
                        "current_value": "sonnet",
                        "options": [
                            {"value": "sonnet", "name": "Sonnet"},
                            {"value": "opus", "name": "Opus"}
                        ]
                    }
                ]
            })),
            available_modes: Some(serde_json::json!({"available_modes": []})),
            available_models: Some(serde_json::json!({"available_models": []})),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    assert_eq!(
        refreshed.handshake.available_modes,
        Some(serde_json::json!({
            "current_mode_id": "build",
            "available_modes": [
                {"id": "build", "name": "Build"},
                {"id": "plan", "name": "Plan"}
            ]
        }))
    );
    assert_eq!(
        refreshed.handshake.available_models,
        Some(serde_json::json!({
            "current_model_id": "sonnet",
            "current_model_label": "Sonnet",
            "available_models": [
                {"id": "sonnet", "label": "Sonnet"},
                {"id": "opus", "label": "Opus"}
            ]
        }))
    );
}

#[tokio::test]
async fn apply_handshake_falls_back_to_available_catalogs_when_config_options_have_no_catalogs() {
    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();
    let explicit_models = serde_json::json!({
        "current_model_id": "explicit",
        "current_model_label": "Explicit",
        "available_models": [{"id": "explicit", "label": "Explicit"}]
    });

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!([
                {
                    "id": "reasoning",
                    "name": "Reasoning",
                    "type": "select",
                    "currentValue": "high",
                    "options": [{"value": "high", "name": "High"}]
                }
            ])),
            available_models: Some(explicit_models.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    assert_eq!(refreshed.handshake.available_models, Some(explicit_models));
}

#[tokio::test]
async fn apply_handshake_prefers_config_options_over_available_catalogs() {
    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();
    let existing_modes = serde_json::json!({
        "current_mode_id": "existing-mode",
        "available_modes": [{"id": "existing-mode", "name": "Existing Mode"}]
    });
    let existing_models = serde_json::json!({
        "current_model_id": "existing-model",
        "current_model_label": "Existing Model",
        "available_models": [{"id": "existing-model", "label": "Existing Model"}]
    });

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            available_modes: Some(existing_modes),
            available_models: Some(existing_models),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!({
                "configOptions": [
                    {
                        "id": "modes",
                        "name": "Mode",
                        "type": "select",
                        "currentValue": "config-mode",
                        "options": [{"value": "config-mode", "name": "Config Mode"}]
                    },
                    {
                        "id": "models",
                        "name": "Model",
                        "type": "select",
                        "currentValue": "config-model",
                        "options": [{"value": "config-model", "name": "Config Model"}]
                    }
                ]
            })),
            available_modes: Some(serde_json::json!({
                "current_mode_id": "incoming-mode",
                "available_modes": [{"id": "incoming-mode", "name": "Incoming Mode"}]
            })),
            available_models: Some(serde_json::json!({
                "current_model_id": "incoming-model",
                "current_model_label": "Incoming Model",
                "available_models": [{"id": "incoming-model", "label": "Incoming Model"}]
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    assert_eq!(
        refreshed.handshake.available_modes,
        Some(serde_json::json!({
            "current_mode_id": "config-mode",
            "available_modes": [{"id": "config-mode", "name": "Config Mode"}]
        }))
    );
    assert_eq!(
        refreshed.handshake.available_models,
        Some(serde_json::json!({
            "current_model_id": "config-model",
            "current_model_label": "Config Model",
            "available_models": [{"id": "config-model", "label": "Config Model"}]
        }))
    );
}

#[tokio::test]
async fn apply_handshake_config_only_partial_prefers_config_options_over_existing_catalogs() {
    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();
    let explicit_modes = serde_json::json!({
        "current_mode_id": "explicit-mode",
        "available_modes": [{"id": "explicit-mode", "name": "Explicit Mode"}]
    });
    let explicit_models = serde_json::json!({
        "current_model_id": "explicit-model",
        "current_model_label": "Explicit Model",
        "available_models": [{"id": "explicit-model", "label": "Explicit Model"}]
    });

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            available_modes: Some(explicit_modes.clone()),
            available_models: Some(explicit_models.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!({
                "configOptions": [
                    {
                        "id": "modes",
                        "name": "Mode",
                        "type": "select",
                        "currentValue": "derived-mode",
                        "options": [{"value": "derived-mode", "name": "Derived Mode"}]
                    },
                    {
                        "id": "models",
                        "name": "Model",
                        "type": "select",
                        "currentValue": "derived-model",
                        "options": [{"value": "derived-model", "name": "Derived Model"}]
                    }
                ]
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    assert_eq!(
        refreshed.handshake.available_modes,
        Some(serde_json::json!({
            "current_mode_id": "derived-mode",
            "available_modes": [{"id": "derived-mode", "name": "Derived Mode"}]
        }))
    );
    assert_eq!(
        refreshed.handshake.available_models,
        Some(serde_json::json!({
            "current_model_id": "derived-model",
            "current_model_label": "Derived Model",
            "available_models": [{"id": "derived-model", "label": "Derived Model"}]
        }))
    );
}

#[tokio::test]
async fn apply_handshake_merges_partial_config_option_updates_before_persisting() {
    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!({
                "config_options": [
                    {
                        "id": "mode",
                        "name": "Mode",
                        "type": "select",
                        "category": "mode",
                        "current_value": "full-access",
                        "options": [
                            {"value": "auto", "name": "Default"},
                            {"value": "full-access", "name": "Full Access"}
                        ]
                    },
                    {
                        "id": "model",
                        "name": "Model",
                        "type": "select",
                        "category": "model",
                        "current_value": "gpt-5.4",
                        "options": [{"value": "gpt-5.4", "name": "gpt-5.4"}]
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Reasoning Effort",
                        "type": "select",
                        "category": "thought_level",
                        "current_value": "low",
                        "options": [{"value": "low", "name": "Low"}]
                    }
                ]
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &opencode.id,
        &AgentHandshake {
            config_options: Some(serde_json::json!({
                "config_options": [
                    {
                        "id": "model",
                        "name": "Model",
                        "type": "select",
                        "category": "model",
                        "current_value": "gpt-5.5",
                        "options": [
                            {"value": "gpt-5.5", "name": "GPT-5.5"},
                            {"value": "gpt-5.4", "name": "gpt-5.4"}
                        ]
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Reasoning Effort",
                        "type": "select",
                        "category": "thought_level",
                        "current_value": "medium",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"}
                        ]
                    }
                ]
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    let config_options =
        extract_config_options_from_value(refreshed.handshake.config_options.as_ref().expect("config options"))
            .expect("decoded config options");

    assert_eq!(config_options.len(), 3);
    assert!(config_options.iter().any(|option| option.id.to_string() == "mode"));
    assert_eq!(
        refreshed.handshake.available_modes,
        Some(serde_json::json!({
            "current_mode_id": "full-access",
            "available_modes": [
                {"id": "auto", "name": "Default"},
                {"id": "full-access", "name": "Full Access"}
            ]
        }))
    );
    assert_eq!(
        refreshed.handshake.available_models,
        Some(serde_json::json!({
            "current_model_id": "gpt-5.5",
            "current_model_label": "GPT-5.5",
            "available_models": [
                {"id": "gpt-5.5", "label": "GPT-5.5"},
                {"id": "gpt-5.4", "label": "gpt-5.4"}
            ]
        }))
    );
}

#[tokio::test]
async fn older_empty_model_and_mode_options_cannot_replace_persisted_selectors() {
    use super::{CatalogSource, CatalogSyncMessage};

    let registry = registry().await;
    let agent = registry.find_builtin_by_backend("opencode").await.unwrap();
    let option = |id: &str, value: &str, options| {
        serde_json::json!({
            "id": id, "name": id, "type": "select", "category": id, "current_value": value, "options": options,
        })
    };
    let new_axes = serde_json::json!([
        option(
            "mode",
            "new-mode",
            serde_json::json!([{"value":"new-mode","name":"New Mode"}])
        ),
        option(
            "model",
            "new-model",
            serde_json::json!([{"value":"new-model","name":"New Model"}])
        ),
    ]);
    let empty_axes = [
        option("mode", "old-mode", serde_json::json!([])),
        option("model", "old-model", serde_json::json!([])),
    ];
    let apply = |epoch, config_options| CatalogSyncMessage {
        persisted: None,
        user_id: "user-a".into(),
        agent_metadata_id: agent.id.clone(),
        handshake: AgentHandshake {
            config_options: Some(config_options),
            ..Default::default()
        },
        source: CatalogSource::session(Some(format!("conv-{epoch}")), epoch, Arc::new(|| false)),
    };
    registry.process_catalog_message(apply(2, new_axes)).await.unwrap();
    let before = registry.get(&agent.id).await.unwrap().handshake;
    let custom = serde_json::json!({
        "id":"new_custom","name":"Custom","type":"select","current_value":"x","options":[{"value":"x","name":"X"}]
    });
    registry
        .process_catalog_message(apply(1, serde_json::json!([empty_axes[0], empty_axes[1], custom,])))
        .await
        .unwrap();
    let after = registry.get(&agent.id).await.unwrap().handshake;
    assert_eq!(after.available_modes, before.available_modes);
    assert_eq!(after.available_models, before.available_models);
    let before = extract_config_options_from_value(before.config_options.as_ref().unwrap()).unwrap();
    let after = extract_config_options_from_value(after.config_options.as_ref().unwrap()).unwrap();
    assert_eq!(before.as_slice(), &after[..2]);
    assert_eq!(after[2].id.to_string(), "new_custom");
}

#[tokio::test]
async fn catalog_consumer_pre_enriches_filters_stale_derived_axes_and_advances_watermarks_after_persist() {
    use super::{CatalogSource, CatalogSyncMessage, next_catalog_source_epoch};
    use std::sync::atomic::{AtomicBool, Ordering};

    let reg = registry().await;
    let opencode = reg.find_builtin_by_backend("opencode").await.unwrap();

    let older_epoch = next_catalog_source_epoch();
    let newer_epoch = next_catalog_source_epoch();

    // 1. If a newer-epoch message for a non-existent row fails to persist (`Ok(None)`),
    //    it MUST NOT advance watermarks, and a mid-flight revoked message must also leave
    //    watermarks untouched (`R13`).
    let midflight_revoked = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&midflight_revoked);
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let checks_clone = Arc::clone(&checks);
    reg.process_catalog_message(CatalogSyncMessage {
        persisted: None,
        user_id: "user-a".into(),
        agent_metadata_id: opencode.id.clone(),
        handshake: AgentHandshake {
            available_models: Some(serde_json::json!({
                "current_model_id": "aborted-model",
                "current_model_label": "Aborted",
                "available_models": [{"id": "aborted-model", "label": "Aborted"}]
            })),
            ..Default::default()
        },
        source: CatalogSource::session(
            Some("conv-revoked".into()),
            newer_epoch + 100,
            Arc::new(move || {
                // Pass initial pre-filter check (call 1), become revoked before DB persist (call 2).
                let call = checks_clone.fetch_add(1, Ordering::SeqCst);
                if call >= 1 {
                    flag_clone.store(true, Ordering::SeqCst);
                }
                flag_clone.load(Ordering::SeqCst)
            }),
        ),
    })
    .await
    .unwrap();

    // 2. Newer session B (`newer_epoch`, `user-a`) updates `available_models` on the shared row:
    let newer_models = serde_json::json!({
        "current_model_id": "claude-sonnet-4-6",
        "current_model_label": "Claude Sonnet 4.6",
        "available_models": [{"id": "claude-sonnet-4-6", "label": "Claude Sonnet 4.6"}]
    });
    reg.process_catalog_message(CatalogSyncMessage {
        persisted: None,
        user_id: "user-a".into(),
        agent_metadata_id: opencode.id.clone(),
        handshake: AgentHandshake {
            available_models: Some(newer_models.clone()),
            ..Default::default()
        },
        source: CatalogSource::session(Some("conv-new".into()), newer_epoch, Arc::new(|| false)),
    })
    .await
    .unwrap();

    // 3. Older session A (`older_epoch`, even from a different user `user-b` sharing the same
    //    `agent_metadata` row) arrives later with `config_options` containing a STALE `models`
    //    select plus a still-eligible `modes` select and `reasoning_effort` select (`R13`):
    reg.process_catalog_message(CatalogSyncMessage {
        persisted: None,
        user_id: "user-b".into(),
        agent_metadata_id: opencode.id.clone(),
        handshake: AgentHandshake {
            config_options: Some(serde_json::json!({
                "config_options": [
                    {
                        "id": "modes",
                        "name": "Mode",
                        "type": "select",
                        "category": "mode",
                        "current_value": "plan",
                        "options": [{"value": "plan", "name": "Plan"}]
                    },
                    {
                        "id": "models",
                        "name": "Model",
                        "type": "select",
                        "category": "model",
                        "current_value": "stale-model",
                        "options": [{"value": "stale-model", "name": "Stale Model"}]
                    },
                    {
                        "id": "reasoning_effort",
                        "name": "Effort",
                        "type": "select",
                        "category": "thought_level",
                        "current_value": "high",
                        "options": [{"value": "high", "name": "High"}]
                    }
                ]
            })),
            ..Default::default()
        },
        source: CatalogSource::session(Some("conv-old".into()), older_epoch, Arc::new(|| false)),
    })
    .await
    .unwrap();

    let refreshed = reg.get(&opencode.id).await.unwrap();
    assert_eq!(
        refreshed.handshake.available_models,
        Some(newer_models),
        "older session's config_options must never re-derive or overwrite newer available_models (R13)"
    );
    assert_eq!(
        refreshed.handshake.available_modes,
        Some(serde_json::json!({
            "current_mode_id": "plan",
            "available_modes": [{"id": "plan", "name": "Plan"}]
        })),
        "eligible non-stale axes on the older session still persist cleanly"
    );
    let persisted_opts =
        extract_config_options_from_value(refreshed.handshake.config_options.as_ref().expect("config_options"))
            .expect("decoded options");
    assert!(
        persisted_opts.iter().all(|opt| opt.id.to_string() != "models"),
        "stale model select must also be stripped from persisted config_options: {persisted_opts:?}"
    );
    assert!(persisted_opts.iter().any(|opt| opt.id.to_string() == "modes"));
    assert!(
        persisted_opts
            .iter()
            .any(|opt| opt.id.to_string() == "reasoning_effort")
    );
}

#[tokio::test]
async fn model_probe_ack_follows_persistence_and_rejects_stale_results() {
    let reg = registry().await;
    let id = reg.find_builtin_by_backend("codex").await.unwrap().id;
    let other = reg.find_builtin_by_backend("claude").await.unwrap();
    let sender = reg.catalog_sender();
    let old = super::CatalogSource::unscoped();
    reg.apply_handshake_inner(
        SYSTEM_DEFAULT_USER_ID,
        &id,
        &AgentHandshake {
            config_options: Some(
                serde_json::json!([{"id":"mode","currentValue":"plan"},{"id":"model","currentValue":"saved"}]),
            ),
            available_models: Some(
                serde_json::json!({"current_model_id":"saved","available_models":[{"id":"saved","label":"Saved"}]}),
            ),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let partial = |id: &str| {
        crate::session_agent::catalog_partial_from_caps(&aionui_session::Capabilities {
            available_models: vec![aionui_session::ModelInfo {
                id: id.into(),
                name: id.into(),
                description: None,
                reasoning_efforts: vec!["high".into()],
            }],
            ..Default::default()
        })
        .unwrap()
    };
    let source = super::CatalogSource::unscoped();
    assert!(sender.publish_models(id.clone(), partial("new"), source).await);
    assert!(!sender.publish_models(id.clone(), partial("old"), old).await);
    assert!(
        !sender
            .publish_models("absent".into(), partial("bad"), super::CatalogSource::unscoped())
            .await
    );
    let saved = reg.get(&id).await.unwrap().handshake;
    let models = saved.available_models.unwrap();
    assert_eq!(models["available_models"][0]["id"], "new");
    assert_eq!(models["current_model_id"], "saved");
    let options = saved.config_options.unwrap();
    let options = options.as_array().unwrap();
    assert!(options.iter().any(|o| o["id"] == "mode" && o["currentValue"] == "plan"));
    assert_eq!(options.iter().filter(|o| o["id"] == "model").count(), 1);
    assert_eq!(
        reg.get(&other.id).await.unwrap().handshake.available_models,
        other.handshake.available_models
    );
}
