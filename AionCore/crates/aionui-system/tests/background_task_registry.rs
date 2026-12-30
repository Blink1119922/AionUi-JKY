use aionui_system::background_tasks::registry::Registry;

#[test]
fn external_seed_is_used_only_at_initialization_and_explicit_reset_preserves_custom_items() {
    let dir = tempfile::tempdir().unwrap();
    let store = Registry::new(dir.path());
    std::fs::create_dir_all(&store.directory).unwrap();
    let path = store.directory.join("registry.seed.json");
    let mut seed: serde_json::Value =
        serde_json::from_str(aionui_system::background_tasks::registry::DEFAULT_SEED).unwrap();
    seed["tasks"].as_array_mut().unwrap().truncate(1);
    seed["tasks"][0]["name"] = serde_json::json!("External seed");
    std::fs::write(&path, seed.to_string()).unwrap();
    let original = store.read().unwrap();
    assert_eq!(original.tasks.len(), 1);
    assert_eq!(original.tasks[0].name, "External seed");
    let mut custom = original.tasks[0].clone();
    custom.id = "custom".into();
    store.add(custom, None).unwrap();
    store.remove("dream_consolidation", None).unwrap();
    assert_eq!(store.read().unwrap().tasks.len(), 1);
    let restored = store.reset(None).unwrap();
    assert_eq!(restored.tasks.len(), 2);
    assert_eq!(restored.task("dream_consolidation").unwrap().name, "External seed");
    assert_eq!(restored.task("custom").unwrap().name, "External seed");
    assert_eq!(store.reset(None).unwrap().revision, restored.revision);
}

#[test]
fn an_empty_name_fallback_cannot_select_an_unrelated_cron_job() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::new(dir.path());
    let spec = serde_json::from_value(serde_json::json!({
        "id":"cron","name":"cron","probes":[{"kind":"aionui_cron","jobId":"absent","nameContains":""}]
    }))
    .unwrap();
    assert_eq!(registry.add(spec, None).unwrap_err().code, "BACKGROUND_TASK_INVALID");
}

#[test]
fn concurrent_writers_with_same_revision_only_one_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let store = Registry::new(dir.path());
    let initial = store.read().unwrap();
    let fence = std::sync::Arc::new(std::sync::Barrier::new(2));
    std::thread::scope(|scope| {
        let handles: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|id| {
                let store = Registry::new(dir.path());
                let gate = fence.clone();
                let mut task = initial.tasks[0].clone();
                task.id = id.into();
                scope.spawn(move || {
                    gate.wait();
                    store.add(task, Some(initial.revision))
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results.iter().find_map(|r| r.as_ref().err()).unwrap().code,
            "BACKGROUND_TASK_REVISION_CONFLICT"
        );
    });
    assert_eq!(store.read().unwrap().tasks.len(), initial.tasks.len() + 1);
}

#[test]
fn independent_writer_changes_are_visible_and_removed_presets_stay_removed() {
    let dir = tempfile::tempdir().unwrap();
    let server = Registry::new(dir.path());
    let cli = Registry::new(dir.path());
    let original = server.read().unwrap();
    assert_eq!(original.revision, 5);
    assert_eq!(original.tasks.len(), 6);
    cli.remove("dream_consolidation", Some(original.revision)).unwrap();
    let edited = server.read().unwrap();
    assert_eq!(edited.tasks.len(), original.tasks.len() - 1);
    assert!(edited.revision > original.revision);
    assert!(cli.remove("jky_backup", Some(original.revision)).is_err());
    let restarted = Registry::new(dir.path());
    assert_eq!(restarted.read().unwrap().tasks.len(), edited.tasks.len());
    restarted.reset(Some(edited.revision)).unwrap();
    assert_eq!(server.read().unwrap().tasks.len(), original.tasks.len());
}
