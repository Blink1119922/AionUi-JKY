use super::*;

fn helper() -> Channel {
    Channel::Conversation {
        user_id: "user".into(),
        conversation_id: "conv".into(),
    }
}
fn retire(id: &str) -> Intent {
    Intent::Retire {
        id: id.into(),
        reason: "obsolete".into(),
    }
}
fn prune(apply: bool) -> Intent {
    Intent::PruneArtifacts { apply }
}
fn fixture() -> (tempfile::TempDir, Registry, RegistryData) {
    let dir = tempfile::tempdir().unwrap();
    let r = Registry::new(dir.path());
    let mut spec = r.read().unwrap().tasks[0].clone();
    spec.id = "legacy".into();
    spec.description = "sensitive description".into();
    let d = r.add(spec, None).unwrap();
    (dir, r, d)
}
fn code(result: Result<Outcome>, status: u16, code: &str) {
    let e = result.unwrap_err();
    assert_eq!((e.status, e.code), (status, code));
}
#[test]
fn s0_read_only_missing_registry_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let r = Registry::new(dir.path());
    assert_eq!(r.read_existing().unwrap_err().code, "BACKGROUND_TASK_REGISTRY_MISSING");
    assert_eq!(r.plan().unwrap_err().status, 404);
    assert!(!r.directory.exists());
}
#[test]
fn s1_conversation_effect_rejects_every_growth() {
    let (_dir, r, mut before) = fixture();
    before.tasks[0].enabled = false;
    let old = r.retired().unwrap();
    for field in [
        "probes",
        "command",
        "actions",
        "enabled",
        "name",
        "description",
        "mode",
        "sources",
        "schemaVersion",
        "id",
        "removed",
        "duplicate",
    ] {
        let mut after = before.clone();
        let t = &mut after.tasks[0];
        match field {
            "probes" => t.probes.reverse(),
            "command" => t
                .probes
                .push(ProbeSpec::Command(before.sources["jky_bg_status"].clone())),
            "actions" => t.actions.clear(),
            "enabled" => t.enabled = true,
            "name" => t.name.push('x'),
            "description" => t.description.push('x'),
            "mode" => t.mode = Mode::OnDemand,
            "sources" => after.sources.clear(),
            "schemaVersion" => after.schema_version = 2,
            "id" => {
                let mut t = t.clone();
                t.id = "new".into();
                after.tasks.push(t);
            }
            "removed" => {
                after.tasks.pop();
            }
            "duplicate" => after.tasks.push(before.tasks[0].clone()),
            _ => unreachable!(),
        }
        let e = check_effect(&before, &after, &old, &old, &BTreeSet::new()).unwrap_err();
        assert_eq!(
            (e.status, e.code),
            (403, "BACKGROUND_TASK_CONVERSATION_EFFECT_FORBIDDEN")
        );
        let expected = match field {
            "command" => "probes",
            "removed" => "spec",
            "duplicate" => "id",
            _ => field,
        };
        assert_eq!(e.details.unwrap()["violations"][0]["field"], expected);
    }
    before.tasks[0].enabled = true;
    let after = r
        .maintain(helper(), retire("legacy"), Some(before.revision))
        .unwrap()
        .registry;
    let mut new = r.retired().unwrap();
    assert!(check_effect(&after, &after, &new, &old, &BTreeSet::new()).is_err());
    new.entries[0].spec.name.push('x');
    assert!(check_effect(&before, &after, &old, &new, &BTreeSet::new()).is_err());
}
#[test]
fn s2_retire_writes_tombstone_before_registry_and_is_idempotent() {
    let (_dir, r, d) = fixture();
    let v = Some(d.revision);
    let e = r
        .maintain_with(helper(), retire("legacy"), v, |_| {
            Err(storage("simulated write failure"))
        })
        .unwrap_err();
    assert_eq!(e.status, 500);
    assert_eq!(r.read_existing().unwrap(), d);
    let ledger = r.retired().unwrap();
    assert_eq!(&ledger.find("legacy").unwrap().spec, d.task("legacy").unwrap());
    let out = r.maintain(helper(), retire("legacy"), v).unwrap();
    assert_eq!(out.registry.revision, d.revision + 1);
    assert!(out.registry.task("legacy").is_err());
    assert_eq!(r.retired().unwrap(), ledger);
    let history: Vec<Value> = read_json(&r.directory.join("runs/registry-maintenance.json"))
        .unwrap()
        .unwrap();
    assert_eq!(history[0]["conversationId"], "conv");
    assert_eq!(history[0]["state"], "finished");
    assert_eq!(history[1]["success"], false);
    assert!(!json!(history).to_string().contains("sensitive description"));
}
fn stale_seed(r: &Registry, d: &RegistryData) {
    r.maintain(helper(), retire("legacy"), Some(d.revision)).unwrap();
    let mut seed = d.clone();
    let mut hot = d.tasks[0].clone();
    hot.id = "hot_state_mirror".into();
    seed.tasks = vec![hot, d.task("legacy").unwrap().clone(), d.tasks[0].clone()];
    write_json(&r.directory.join("registry.seed.json"), &seed).unwrap();
}
#[test]
fn s3_reset_seed_never_resurrects_builtin_retired_or_tombstoned() {
    let (_dir, r, d) = fixture();
    stale_seed(&r, &d);
    r.remove("jky_backup", None).unwrap();
    let data = r.reset(None).unwrap();
    for id in ["legacy", "hot_state_mirror", "jky_backup"] {
        assert!(data.task(id).is_err());
    }
}
#[test]
fn s4_missing_registry_reinit_skips_retired() {
    let (_dir, r, d) = fixture();
    stale_seed(&r, &d);
    fs::remove_file(r.directory.join("registry.json")).unwrap();
    assert_eq!(r.read().unwrap().tasks, vec![d.tasks[0].clone()]);
}
#[test]
fn s5_maintenance_keeps_registry_wire_fields_unchanged() {
    let (_dir, r, d) = fixture();
    let mut data = d.clone();
    data.tasks[0].description = "kept".into();
    r.update(&data.tasks[0].id, data.tasks[0].clone(), None).unwrap();
    let v = r
        .maintain(helper(), retire("legacy"), Some(d.revision + 1))
        .unwrap()
        .registry
        .revision;
    r.maintain(helper(), prune(true), Some(v)).unwrap();
    let wire: Value = read_json(&r.directory.join("registry.json")).unwrap().unwrap();
    fn keys(v: &Value) -> BTreeSet<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }
    assert_eq!(wire["schemaVersion"], 1);
    assert_eq!(
        keys(&wire),
        BTreeSet::from(["schemaVersion", "updatedAt", "revision", "sources", "tasks"])
    );
    for task in wire["tasks"].as_array().unwrap() {
        let mut expected = BTreeSet::from(["id", "name", "enabled", "mode", "probes", "actions"]);
        if task.get("description").is_some() {
            expected.insert("description");
        }
        assert_eq!(keys(task), expected);
    }
    assert_eq!(
        keys(&wire["sources"]["jky_bg_status"]),
        BTreeSet::from(["program", "args", "timeoutMs"])
    );
}
#[test]
fn s6_builtin_retired_disjoint_from_default_seed() {
    let d = Registry::decode(DEFAULT_SEED.as_bytes()).unwrap();
    assert_eq!((d.revision, d.tasks.len()), (5, 6));
    assert!(d.tasks.iter().all(|t| !BUILTIN_RETIRED_IDS.contains(&t.id.as_str())));
    assert!(BUILTIN_RETIRED_IDS.contains(&"hot_state_mirror"));
    assert!(d.task("backup_auto_cleanup").is_ok());
    assert!(d.task("periodic_governance_retro").is_ok());
    assert!(!DEFAULT_SEED.contains("ProbeAndSync"));
}

#[test]
fn s7_artifact_names_require_exact_ascii_shapes() {
    for name in [
        "registry.json.bak-20261217",
        "registry.json.bak-20261217-1234",
        "registry.json.bak-20261217_12345",
        "registry.json.bak-20261217-123456",
        ".tmpAb12Xz",
    ] {
        assert!(is_artifact_name(name), "rejected {name:?}");
    }
    for name in [
        "registry.json.bak-2026121",
        "registry.json.bak-202612178",
        "registry.json.bak-20261217-123",
        "registry.json.bak-20261217-1234567",
        "registry.json.bak-20261217-",
        "registry.json.bak-20261217.txt",
        "registry.json.bak-20261217.1234",
        "registry.json.bak-2026121a",
        "registry.json.bak-20261217_123a",
        "registry.json.bak-2026121７",
        "registry.json.bak-20261217-123４",
        ".tmp12345",
        ".tmp1234567",
        ".tmp12345_",
        ".tmp123４５６",
        ".tmp1234é",
        ".tmp123456\n",
        "x.tmp123456",
    ] {
        assert!(!is_artifact_name(name), "accepted {name:?}");
    }
}

#[test]
fn s7_prune_only_touches_whitelisted_direct_children() {
    let (root, r, d) = fixture();
    r.maintain(helper(), retire("legacy"), Some(d.revision)).unwrap();
    let rev = Some(d.revision + 1);
    let dir = &r.directory;
    write_json(&dir.join("registry.seed.json"), &d).unwrap();
    let keep = [
        "registry.json",
        "registry.lock",
        "registry.seed.json",
        "retired.json",
        "runs/registry-maintenance.json",
        "runs/x.json",
        "runs/.tmpABC123",
        "registry.json.bak-20991231a",
        "registry.json.bak-20991231_123",
        "registry.json.bak-20991231_1234567",
        ".bak",
        ".tmp",
        ".tmp12345_",
        ".tmp9999999",
        "evil.txt",
    ];
    for name in keep {
        if !dir.join(name).exists() {
            fs::write(dir.join(name), b"x").unwrap();
        }
    }
    let temp = tempfile::NamedTempFile::new_in(dir).unwrap();
    let (_, path) = temp.keep().unwrap();
    let temp_name = path.file_name().unwrap().to_str().unwrap();
    assert!(is_artifact_name(temp_name));
    let delete = [
        "registry.json.bak-20261217",
        "registry.json.bak-20261217-1234",
        "registry.json.bak-20261217_123456",
        temp_name,
    ];
    for name in delete {
        fs::write(dir.join(name), b"test").unwrap();
    }
    let link = dir.join("registry.json.bak-20991231");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join(".tmpabc123"), b"keep").unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join(".tmpabc123"), &link).unwrap();
    let preview = r.maintain(helper(), prune(false), None).unwrap();
    assert_eq!(preview.artifacts.len(), delete.len());
    assert!(delete.iter().all(|p| dir.join(p).exists()));
    let out = r.maintain(helper(), prune(true), rev).unwrap();
    assert_eq!(out.pruned.len(), delete.len());
    assert_eq!(Some(r.read_existing().unwrap().revision), rev);
    assert!(delete.iter().all(|p| !dir.join(p).exists()));
    assert!(keep.iter().all(|p| dir.join(p).exists()));
    assert!(link.exists() && outside.join(".tmpabc123").exists());
}
#[test]
fn s8_prune_refuses_when_registry_invalid() {
    let (_dir, r, mut d) = fixture();
    let bak = r.directory.join("registry.json.bak-20261217");
    fs::write(&bak, b"valuable").unwrap();
    d.schema_version = 0;
    let path = r.directory.join("registry.json");
    write_json(&path, &d).unwrap();
    code(
        r.maintain(helper(), prune(true), Some(d.revision)),
        409,
        "BACKGROUND_TASK_PRUNE_REFUSED",
    );
    fs::remove_file(&path).unwrap();
    code(
        r.maintain(helper(), prune(true), Some(d.revision)),
        409,
        "BACKGROUND_TASK_PRUNE_REFUSED",
    );
    assert!(bak.exists() && !path.exists());
}
#[test]
fn s9_conversation_write_requires_and_checks_revision() {
    let (_dir, r, d) = fixture();
    for op in [retire("legacy"), prune(true)] {
        code(
            r.maintain(helper(), op.clone(), None),
            428,
            "BACKGROUND_TASK_REVISION_REQUIRED",
        );
        code(
            r.maintain(helper(), op, Some(d.revision - 1)),
            409,
            "BACKGROUND_TASK_REVISION_CONFLICT",
        );
    }
    assert_eq!(r.read_existing().unwrap(), d);
}
#[test]
fn s10_add_of_tombstoned_id_conflicts_on_all_channels() {
    let (_dir, r, d) = fixture();
    let task = d.task("legacy").unwrap();
    r.maintain(helper(), retire("legacy"), Some(d.revision)).unwrap();
    let rev = Some(d.revision + 1);
    for channel in [Channel::LocalCli, Channel::OwnerHttp, helper()] {
        code(
            r.maintain(channel, Intent::Add(task.clone()), rev),
            409,
            "BACKGROUND_TASK_RETIRED",
        );
    }
    let restore = Intent::Restore("legacy".into());
    for channel in [Channel::OwnerHttp, helper()] {
        code(
            r.maintain(channel, restore.clone(), rev),
            403,
            "BACKGROUND_TASK_CONVERSATION_FORBIDDEN",
        );
    }
    let out = r.maintain(Channel::LocalCli, restore, rev).unwrap();
    assert_eq!(out.registry.task("legacy").unwrap(), task);
    assert!(r.retired().unwrap().entries.is_empty());
    r.remove("legacy", None).unwrap();
    r.add(task.clone(), None).unwrap();
}
#[test]
fn s11_seed_retire_forbidden_from_conversation() {
    let (_dir, r, mut d) = fixture();
    d.tasks.retain(|t| t.id == "legacy");
    write_json(&r.directory.join("registry.seed.json"), &d).unwrap();
    for id in ["legacy", "jky_backup"] {
        code(
            r.maintain(helper(), retire(id), Some(d.revision)),
            403,
            "BACKGROUND_TASK_SEED_PROTECTED",
        );
    }
    assert!(r.retired().unwrap().entries.is_empty());
}

#[test]
fn ledger_limit_refuses_without_eviction() {
    let (_dir, r, d) = fixture();
    let mut ledger = r.retired().unwrap();
    for n in 0..256 {
        let mut spec = d.tasks[0].clone();
        spec.id = format!("old{n}");
        ledger.entries.push(Entry {
            id: spec.id.clone(),
            retired_at: now(),
            spec,
            revision: 1,
            reason: "old".into(),
            channel: "local_cli".into(),
            user_id: "owner".into(),
            conversation_id: None,
        });
    }
    write_json(&r.directory.join("retired.json"), &ledger).unwrap();
    code(
        r.maintain(helper(), retire("legacy"), Some(d.revision)),
        409,
        "BACKGROUND_TASK_TOMBSTONE_FULL",
    );
    assert_eq!(r.retired().unwrap(), ledger);
    assert_eq!(r.read_existing().unwrap(), d);
}
#[test]
fn failed_final_audit_reports_committed_state() {
    let (_dir, r, d) = fixture();
    let audit = r.directory.join("runs/registry-maintenance.json");
    let err = r
        .maintain_with(helper(), retire("legacy"), Some(d.revision), |data| {
            let history: Vec<Value> = read_json(&audit)?.unwrap();
            assert_eq!(history[0]["state"], "started");
            r.save(data)?;
            fs::remove_file(&audit).unwrap();
            fs::create_dir(&audit).unwrap();
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err.code, "BACKGROUND_TASK_AUDIT_INCOMPLETE");
    assert_eq!(err.details.unwrap()["committed"], true);
    assert!(r.read_existing().unwrap().task("legacy").is_err());
}
