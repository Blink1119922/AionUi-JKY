use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub enum Channel {
    LocalCli,
    OwnerHttp,
    Conversation { user_id: String, conversation_id: String },
}

#[derive(Clone, Debug)]
pub enum Intent {
    Add(TaskSpec),
    Update(String, TaskSpec),
    Remove(String),
    Reset,
    Retire { id: String, reason: String },
    Restore(String),
    PruneArtifacts { apply: bool },
}

#[derive(Debug)]
pub struct Outcome {
    pub registry: RegistryData,
    pub artifacts: Vec<Value>,
    pub pruned: Vec<String>,
}
impl Outcome {
    pub fn receipt(&self) -> Value {
        json!({"revision":self.registry.revision,"artifacts":self.artifacts,"pruned":self.pruned})
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Retired {
    schema_version: u32,
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry {
    id: String,
    retired_at: String,
    channel: String,
    user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation_id: Option<String>,
    reason: String,
    revision: u64,
    spec: TaskSpec,
}

impl Retired {
    fn find(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }
}

impl Channel {
    fn identity(&self) -> (&str, &str, Option<&str>) {
        match self {
            Self::LocalCli => ("local_cli", "owner", None),
            Self::OwnerHttp => ("owner_http", "owner", None),
            Self::Conversation {
                user_id,
                conversation_id,
            } => ("conversation", user_id, Some(conversation_id)),
        }
    }
}

// Exhaustive destructuring forces a security decision when a wire field is added.
fn check_effect(
    before: &RegistryData,
    after: &RegistryData,
    old: &Retired,
    new: &Retired,
    seeds: &BTreeSet<String>,
) -> Result<()> {
    let RegistryData {
        schema_version,
        revision: _,
        updated_at: _,
        sources,
        tasks,
    } = after;
    let mut violations = Vec::new();
    let mut reject = |id: &str, field: &str| violations.push(json!({"taskId":id,"field":field}));
    if *schema_version != before.schema_version {
        reject("", "schemaVersion");
    }
    if *sources != before.sources {
        reject("", "sources");
    }
    let mut seen = BTreeSet::new();
    for TaskSpec {
        enabled,
        id,
        name,
        description,
        mode,
        probes,
        actions,
    } in tasks
    {
        let Ok(prev) = before.task(id) else {
            reject(id, "id");
            continue;
        };
        if !seen.insert(id) {
            reject(id, "id");
        }
        if *enabled != prev.enabled {
            reject(id, "enabled");
        }
        if *name != prev.name {
            reject(id, "name");
        }
        if *description != prev.description {
            reject(id, "description");
        }
        if *mode != prev.mode {
            reject(id, "mode");
        }
        if *probes != prev.probes {
            reject(id, "probes");
        }
        if *actions != prev.actions {
            reject(id, "actions");
        }
    }
    for task in &before.tasks {
        if seen.contains(&task.id) {
            continue;
        }
        if seeds.contains(&task.id) {
            return Err(TaskError::new(
                403,
                "BACKGROUND_TASK_SEED_PROTECTED",
                "Ask the owner to manage preset tasks in the UI",
            ));
        }
        if new.find(&task.id).map(|e| &e.spec) != Some(task) {
            reject(&task.id, "spec");
        }
    }
    if new.schema_version != old.schema_version || !new.entries.starts_with(&old.entries) {
        reject("", "retired");
    }
    for entry in new.entries.iter().skip(old.entries.len()) {
        if seen.contains(&entry.id) || before.task(&entry.id).ok() != Some(&entry.spec) || old.find(&entry.id).is_some()
        {
            reject(&entry.id, "retired");
        }
    }
    if violations.is_empty() {
        return Ok(());
    }
    let mut e = TaskError::new(
        403,
        "BACKGROUND_TASK_CONVERSATION_EFFECT_FORBIDDEN",
        "Conversation may only retire non-preset tasks",
    );
    e.details = Some(json!({"violations":violations}));
    Err(e)
}

fn write_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let dir = path.parent().expect("sidecar directory");
    fs::create_dir_all(dir).map_err(storage)?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(storage)?;
    serde_json::to_writer_pretty(&mut file, data).map_err(storage)?;
    file.as_file().sync_all().map_err(storage)?;
    file.persist(path).map_err(storage)?;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(storage),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(storage(e)),
    }
}

fn is_artifact_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if let Some(token) = bytes.strip_prefix(b".tmp") {
        return token.len() == 6 && token.iter().all(u8::is_ascii_alphanumeric);
    }
    let Some(backup) = bytes.strip_prefix(b"registry.json.bak-") else {
        return false;
    };
    let Some((date, suffix)) = backup.split_first_chunk::<8>() else {
        return false;
    };
    date.iter().all(u8::is_ascii_digit)
        && match suffix {
            [] => true,
            [b'-' | b'_', time @ ..] => (4..=6).contains(&time.len()) && time.iter().all(u8::is_ascii_digit),
            _ => false,
        }
}

fn regular(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = fs::symlink_metadata(path).map_err(storage)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Ok(None);
        }
    }
    Ok(meta.is_file().then_some(meta))
}

impl Registry {
    pub(super) fn retired(&self) -> Result<Retired> {
        let data = read_json(&self.directory.join("retired.json"))?.unwrap_or(Retired {
            schema_version: 1,
            entries: vec![],
        });
        let mut ids = BTreeSet::new();
        if data.schema_version != 1
            || data
                .entries
                .iter()
                .any(|e| e.id != e.spec.id || !valid_id(&e.id) || !ids.insert(&e.id))
        {
            return Err(storage("Invalid retired task ledger"));
        }
        Ok(data)
    }
    pub(super) fn filtered_seed(&self, retired: &Retired) -> Result<RegistryData> {
        let mut seed = self.seed()?;
        seed.tasks
            .retain(|t| !BUILTIN_RETIRED_IDS.contains(&t.id.as_str()) && retired.find(&t.id).is_none());
        Ok(seed)
    }
    fn seed_ids(seed: &RegistryData) -> Result<BTreeSet<String>> {
        let defaults = Self::decode(DEFAULT_SEED.as_bytes())?;
        Ok(defaults.tasks.iter().chain(&seed.tasks).map(|t| t.id.clone()).collect())
    }
    fn artifacts(&self) -> Result<Vec<Value>> {
        let mut items = vec![];
        for entry in fs::read_dir(&self.directory).map_err(storage)? {
            let entry = entry.map_err(storage)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !is_artifact_name(&name) {
                continue;
            }
            let Some(meta) = regular(&entry.path())? else { continue };
            let modified: chrono::DateTime<chrono::Utc> = meta.modified().map_err(storage)?.into();
            items.push(
                json!({"name":name,"size":meta.len(),"modifiedAt":modified.to_rfc3339(),"prunable":true,
              "why":if name.starts_with(".tmp"){"temporary"}else{"backup"}}),
            );
        }
        items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(items)
    }
    pub fn plan(&self) -> Result<Value> {
        let data = self.read_existing()?;
        let seed = self.seed()?;
        let ids = Self::seed_ids(&seed)?;
        let tasks: Vec<_> = data
            .tasks
            .iter()
            .map(|t| {
                let kinds: BTreeSet<_> = t
                    .probes
                    .iter()
                    .map(|p| json!(p))
                    .chain(t.actions.values().map(|a| json!(a)))
                    .map(|b| b["kind"].as_str().unwrap().to_owned())
                    .collect();
                json!({"id":t.id,"enabled":t.enabled,"inSeed":ids.contains(&t.id),"bindingKinds":kinds})
            })
            .collect();
        let retired: Vec<_> = self
            .retired()?
            .entries
            .iter()
            .map(|e| json!({"id":e.id,"retiredAt":e.retired_at,"channel":e.channel,"reason":e.reason}))
            .collect();
        let source = if self.directory.join("registry.seed.json").exists() {
            "registry.seed.json"
        } else {
            "embedded"
        };
        Ok(
            json!({"revision":data.revision,"tasks":tasks,"retired":retired,"artifacts":self.artifacts()?,
            "seed":{"source":source,"revision":seed.revision,"builtinRetired":BUILTIN_RETIRED_IDS}}),
        )
    }

    pub fn maintain(&self, channel: Channel, intent: Intent, expected_revision: Option<u64>) -> Result<Outcome> {
        self.maintain_with(channel, intent, expected_revision, |data| self.save(data))
    }

    fn maintain_with(
        &self,
        channel: Channel,
        intent: Intent,
        expected: Option<u64>,
        save: impl FnOnce(&RegistryData) -> Result<()>,
    ) -> Result<Outcome> {
        use Intent::*;
        let conversation = matches!(
            channel,
            Channel::Conversation {
                user_id: _,
                conversation_id: _
            }
        );
        let preview = matches!(intent, PruneArtifacts { apply: false });
        if conversation && !preview && expected.is_none() {
            return Err(TaskError::new(
                428,
                "BACKGROUND_TASK_REVISION_REQUIRED",
                "Pass expectedRevision from plan",
            ));
        }
        let _lock = self.lock()?;
        let before = if matches!(intent, PruneArtifacts { apply: _ }) {
            self.read_existing().map_err(|_| {
                TaskError::new(
                    409,
                    "BACKGROUND_TASK_PRUNE_REFUSED",
                    "A valid registry is required for cleanup",
                )
            })?
        } else if conversation {
            self.read_existing()?
        } else {
            self.load_locked(false)?
        };
        if expected.is_some_and(|n| n != before.revision) {
            return Err(TaskError::new(
                409,
                "BACKGROUND_TASK_REVISION_CONFLICT",
                "Registry revision changed",
            ));
        }
        let old = self.retired()?;
        if let Add(t) = &intent
            && old.find(&t.id).is_some()
        {
            return Err(TaskError::new(
                409,
                "BACKGROUND_TASK_RETIRED",
                "Restore this retired task from the local owner CLI",
            ));
        }
        if (conversation && !matches!(intent, Retire { id: _, reason: _ } | PruneArtifacts { apply: _ }))
            || (matches!(intent, Restore(_)) && !matches!(channel, Channel::LocalCli))
        {
            return Err(TaskError::new(
                403,
                "BACKGROUND_TASK_CONVERSATION_FORBIDDEN",
                "Local owner session required",
            ));
        }
        let (actor, user, session) = channel.identity();
        let mut retired = old.clone();
        let mut data = before.clone();
        let mut artifacts = vec![];
        let (op, id, reason) = match intent {
            Add(spec) => {
                if matches!(channel, Channel::OwnerHttp) {
                    Self::check_http_bindings(None, &spec)?;
                }
                if data.task(&spec.id).is_ok() {
                    return Err(TaskError::new(
                        409,
                        "BACKGROUND_TASK_ALREADY_EXISTS",
                        "Task already exists",
                    ));
                }
                let id = spec.id.clone();
                data.tasks.push(spec);
                ("add", Some(id), String::new())
            }
            Update(id, spec) => {
                if spec.id != id {
                    return Err(TaskError::invalid("Task ID cannot change"));
                }
                let prev = data
                    .tasks
                    .iter_mut()
                    .find(|t| t.id == id)
                    .ok_or_else(TaskError::missing)?;
                if matches!(channel, Channel::OwnerHttp) {
                    Self::check_http_bindings(Some(prev), &spec)?;
                }
                *prev = spec;
                ("update", Some(id), String::new())
            }
            Remove(id) => {
                data.task(&id)?;
                data.tasks.retain(|t| t.id != id);
                ("remove", Some(id), String::new())
            }
            Reset => {
                let seed = self.filtered_seed(&old)?;
                for (id, c) in seed.sources {
                    data.sources.entry(id).or_insert(c);
                }
                for task in seed.tasks {
                    if data.task(&task.id).is_err() {
                        data.tasks.push(task);
                    }
                }
                ("reset", None, String::new())
            }
            Retire { id, reason } => {
                if reason.trim().is_empty() {
                    return Err(TaskError::invalid("A retirement reason is required"));
                }
                let spec = data.task(&id)?;
                if let Some(entry) = old.find(&id) {
                    if &entry.spec != spec {
                        return Err(TaskError::new(
                            409,
                            "BACKGROUND_TASK_RETIRED",
                            "Retirement already recorded with different spec",
                        ));
                    }
                } else {
                    retired.entries.push(Entry {
                        id: id.clone(),
                        spec: spec.clone(),
                        revision: data.revision,
                        reason: reason.clone(),
                        retired_at: now(),
                        channel: actor.into(),
                        user_id: user.into(),
                        conversation_id: session.map(str::to_owned),
                    });
                }
                data.tasks.retain(|t| t.id != id);
                ("retire", Some(id), reason)
            }
            Restore(id) => {
                let entry = old.find(&id).ok_or_else(TaskError::missing)?;
                match data.task(&id) {
                    Ok(spec) if spec != &entry.spec => {
                        return Err(TaskError::new(
                            409,
                            "BACKGROUND_TASK_ALREADY_EXISTS",
                            "Task already exists",
                        ));
                    }
                    Ok(_) => (),
                    Err(_) => data.tasks.push(entry.spec.clone()),
                }
                retired.entries.retain(|e| e.id != id);
                ("restore", Some(id), String::new())
            }
            PruneArtifacts { apply: _ } => {
                artifacts = self.artifacts()?;
                if preview {
                    return Ok(Outcome {
                        registry: data,
                        artifacts,
                        pruned: vec![],
                    });
                }
                ("prune-artifacts", None, "Clean registry artifacts".into())
            }
        };
        if conversation {
            check_effect(&before, &data, &old, &retired, &Self::seed_ids(&self.seed()?)?)?;
        }
        if retired.entries.len() > 256 {
            return Err(TaskError::new(
                409,
                "BACKGROUND_TASK_TOMBSTONE_FULL",
                "Retirement ledger is full",
            ));
        }
        let changed = data != before;
        if changed {
            data.validate()?;
            data.revision = data
                .revision
                .checked_add(1)
                .ok_or_else(|| storage("Revision overflow"))?;
            data.updated_at = now();
        }
        let audit = self.directory.join("runs/registry-maintenance.json");
        let mut history: Vec<Value> = read_json(&audit)?.unwrap_or_default();
        let mut run = json!({"runId":uuid::Uuid::now_v7().to_string(),"at":now(),"state":"started","channel":actor,"userId":user,
            "op":op,"revisionBefore":before.revision,"reason":reason,"success":false});
        if let Some(session) = session {
            run["conversationId"] = json!(session);
        }
        if let Some(id) = id {
            run["taskId"] = json!(id);
        }
        history.insert(0, run);
        history.truncate(100);
        write_json(&audit, &history)?;
        let ledger = self.directory.join("retired.json");
        let mut pruned = vec![];
        let mut committed = false;
        let result = (|| -> Result<()> {
            // A crash may leave both copies. Retry only when they agree.
            if retired.entries.len() > old.entries.len() {
                write_json(&ledger, &retired)?;
            }
            if changed {
                save(&data)?;
                committed = true;
            }
            if retired.entries.len() < old.entries.len() {
                write_json(&ledger, &retired)?;
            }
            for item in &artifacts {
                let name = item["name"].as_str().expect("artifact file name");
                let path = self.directory.join(name);
                if regular(&path)?.is_some() {
                    fs::remove_file(path).map_err(storage)?;
                    pruned.push(name.to_owned());
                    committed = true;
                }
            }
            Ok(())
        })();
        let run = &mut history[0];
        run["state"] = json!("finished");
        run["success"] = json!(result.is_ok());
        run["revisionAfter"] = json!(if committed { data.revision } else { before.revision });
        if let Err(e) = &result {
            run["error"] = json!(e.code);
        }
        if op == "prune-artifacts" {
            run["pruned"] = json!(pruned);
        }
        if write_json(&audit, &history).is_err() {
            let mut e = TaskError::new(
                500,
                "BACKGROUND_TASK_AUDIT_INCOMPLETE",
                "Final maintenance audit could not be saved",
            );
            e.details = Some(json!({"committed":committed || result.is_ok()}));
            return Err(e);
        }
        result?;
        Ok(Outcome {
            registry: data,
            artifacts,
            pruned,
        })
    }
}

#[cfg(test)]
mod tests;
