use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use super::types::*;

mod maintenance;
pub use maintenance::{Channel, Intent, Outcome};
pub const BUILTIN_RETIRED_IDS: &[&str] = &["hot_state_mirror"];

const MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_SEED: &str = include_str!("jky-preset.registry.json");

fn storage(e: impl std::fmt::Display) -> TaskError {
    TaskError::new(500, "BACKGROUND_TASK_REGISTRY_IO", e.to_string())
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn valid_command(c: &CommandSpec) -> bool {
    !c.program.trim().is_empty()
        && c.program.len() <= 4096
        && !c.program.contains('\0')
        && c.cwd
            .as_ref()
            .is_none_or(|dir| !dir.trim().is_empty() && !dir.contains('\0'))
        && c.args.len() <= 128
        && c.args.iter().all(|a| a.len() <= 32768 && !a.contains('\0'))
        && c.timeout_ms.is_none_or(|n| (1..=300_000).contains(&n))
}
fn valid_schedule(s: &ScheduleSelector) -> bool {
    (!s.tasks.is_empty()
        || s.folder.as_ref().is_some_and(|v| !v.trim().is_empty())
        || s.name_prefix.as_ref().is_some_and(|v| !v.trim().is_empty()))
        && s.tasks
            .iter()
            .all(|t| t.starts_with('\\') && t.rsplit('\\').next().is_some_and(|n| !n.trim().is_empty()))
}
fn valid_cron(c: &CronSelector) -> bool {
    (c.job_id.is_some() || c.name_contains.is_some())
        && [&c.job_id, &c.name_contains]
            .into_iter()
            .flatten()
            .all(|s| !s.trim().is_empty())
}
impl RegistryData {
    pub fn validate_task(&self, spec: &TaskSpec) -> Result<()> {
        if !valid_id(&spec.id) || spec.name.trim().is_empty() || spec.probes.is_empty() || spec.probes.len() > 32 {
            return Err(TaskError::invalid("Expected a task ID, name and 1–32 probes"));
        }
        for probe in &spec.probes {
            let valid = match probe {
                ProbeSpec::Command(c) => valid_command(c),
                ProbeSpec::FileFreshness {
                    path, max_age_minutes, ..
                } => !path.trim().is_empty() && *max_age_minutes > 0,
                ProbeSpec::ScheduledTask(s) => valid_schedule(s),
                ProbeSpec::AionuiCron(c) => valid_cron(c),
                ProbeSpec::ReportSelect { source, select_id } => {
                    self.sources.contains_key(source) && !select_id.is_empty()
                }
            };
            if !valid {
                return Err(TaskError::invalid("Invalid probe or unknown report source"));
            }
        }
        for binding in spec.actions.values() {
            let valid = match &binding.target {
                ActionTarget::Command(c) => valid_command(c),
                ActionTarget::AionuiCron(c) => valid_cron(c),
                ActionTarget::ScheduledTask(s) => {
                    valid_schedule(s) && !s.tasks.is_empty() && s.folder.is_none() && s.name_prefix.is_none()
                }
            };
            if !valid {
                return Err(TaskError::invalid("Invalid action target"));
            }
        }
        Ok(())
    }
    pub fn task(&self, id: &str) -> Result<&TaskSpec> {
        self.tasks.iter().find(|t| t.id == id).ok_or_else(TaskError::missing)
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1
            || self.tasks.len() > 512
            || !self.sources.iter().all(|(id, c)| valid_id(id) && valid_command(c))
        {
            return Err(TaskError::invalid(
                "Invalid registry version, task count or report sources",
            ));
        }
        let mut ids = BTreeSet::new();
        for spec in &self.tasks {
            if !ids.insert(&spec.id) {
                return Err(TaskError::invalid("Duplicate task ID"));
            }
            self.validate_task(spec)?;
        }
        Ok(())
    }
}
pub(super) type Stamp = (SystemTime, u64);
#[derive(Clone)]
pub struct Registry {
    pub directory: PathBuf,
    pub(super) generation: Arc<std::sync::atomic::AtomicU64>,
    cache: Arc<Mutex<Option<(Stamp, RegistryData)>>>,
}
impl Registry {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            directory: data_dir.join("background-tasks"),
            generation: Default::default(),
            cache: Default::default(),
        }
    }
    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.directory).map_err(storage)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join("registry.lock"))
            .map_err(storage)?;
        fs2::FileExt::lock_exclusive(&file).map_err(storage)?;
        Ok(file)
    }
    fn decode(bytes: &[u8]) -> Result<RegistryData> {
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        let data: RegistryData = serde_json::from_slice(bytes).map_err(|e| TaskError::invalid(e.to_string()))?;
        data.validate()?;
        Ok(data)
    }
    fn read_file(file: File) -> Result<RegistryData> {
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes).map_err(storage)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(TaskError::invalid("Registry exceeds size limit"));
        }
        Self::decode(&bytes)
    }
    pub fn seed(&self) -> Result<RegistryData> {
        match File::open(self.directory.join("registry.seed.json")) {
            Ok(f) => Self::read_file(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::decode(DEFAULT_SEED.as_bytes()),
            Err(e) => Err(storage(e)),
        }
    }
    fn save(&self, data: &RegistryData) -> Result<()> {
        data.validate()?;
        let bytes = serde_json::to_vec_pretty(data).map_err(storage)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(TaskError::invalid("Registry exceeds size limit"));
        }
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory).map_err(storage)?;
        temp.write_all(&bytes).map_err(storage)?;
        let path = self.directory.join("registry.json");
        // Windows can give two quick replacements the same write timestamp.
        // Keep the cache key distinct even when a rename has the same byte length.
        if let Ok(old) = fs::metadata(&path) {
            let previous = old.modified().map_err(storage)?;
            if temp
                .as_file()
                .metadata()
                .map_err(storage)?
                .modified()
                .map_err(storage)?
                <= previous
            {
                let next = previous
                    .checked_add(std::time::Duration::from_millis(1))
                    .ok_or_else(|| storage("Registry modification time overflow"))?;
                temp.as_file().set_modified(next).map_err(storage)?;
            }
        }
        temp.as_file().sync_all().map_err(storage)?;
        temp.persist(path).map_err(storage)?;
        self.generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *self.cache.lock().map_err(storage)? = None;
        Ok(())
    }
    fn load_locked(&self, use_cache: bool) -> Result<RegistryData> {
        let path = self.directory.join("registry.json");
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut seed = self.filtered_seed(&self.retired()?)?;
                seed.updated_at = now();
                self.save(&seed)?;
                return Ok(seed);
            }
            Err(e) => return Err(storage(e)),
        };
        let meta = file.metadata().map_err(storage)?;
        let stamp = (meta.modified().map_err(storage)?, meta.len());
        let mut cache = self.cache.lock().map_err(storage)?;
        if let Some((old, data)) = &*cache
            && use_cache
            && *old == stamp
        {
            return Ok(data.clone());
        }
        let data = Self::read_file(file)?;
        *cache = Some((stamp, data.clone()));
        Ok(data)
    }
    pub(super) fn view(&self) -> Result<(RegistryData, Stamp)> {
        let _lock = self.lock()?;
        let data = self.load_locked(true)?;
        let meta = fs::metadata(self.directory.join("registry.json")).map_err(storage)?;
        Ok((data, (meta.modified().map_err(storage)?, meta.len())))
    }
    pub fn read(&self) -> Result<RegistryData> {
        let _lock = self.lock()?;
        self.load_locked(true)
    }
    /// Read the atomically published file without creating directories, locks or seed data.
    pub fn read_existing(&self) -> Result<RegistryData> {
        let file = File::open(self.directory.join("registry.json")).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                TaskError::new(
                    404,
                    "BACKGROUND_TASK_REGISTRY_MISSING",
                    "Background task registry does not exist",
                )
            } else {
                storage(e)
            }
        })?;
        Self::read_file(file)
    }
    /// HTTP may retain previously installed command bindings in the same task and role.
    /// Compare under the edit lock so a concurrent local revocation wins.
    fn check_http_bindings(old: Option<&TaskSpec>, new: &TaskSpec) -> Result<()> {
        let has_commands = |spec: &TaskSpec| {
            spec.probes.iter().any(|p| matches!(p, ProbeSpec::Command(_)))
                || spec
                    .actions
                    .values()
                    .any(|b| matches!(b.target, ActionTarget::Command(_)))
        };
        // An HTTP client may edit metadata on a local command task. Reordering,
        // duplicating or repurposing a command changes when it runs.
        if (has_commands(new) || old.is_some_and(has_commands))
            && !old.is_some_and(|s| {
                s.probes == new.probes && s.actions == new.actions && s.mode == new.mode && s.enabled == new.enabled
            })
        {
            return Err(TaskError::new(
                403,
                "BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI",
                "Register new command bindings with the local aioncore config background-tasks CLI",
            ));
        }
        Ok(())
    }
    pub fn add_http(&self, spec: TaskSpec, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self.maintain(Channel::OwnerHttp, Intent::Add(spec), expected)?.registry)
    }
    pub fn update_http(&self, id: &str, spec: TaskSpec, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self
            .maintain(Channel::OwnerHttp, Intent::Update(id.into(), spec), expected)?
            .registry)
    }
    pub fn add(&self, spec: TaskSpec, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self.maintain(Channel::LocalCli, Intent::Add(spec), expected)?.registry)
    }
    pub fn update(&self, id: &str, spec: TaskSpec, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self
            .maintain(Channel::LocalCli, Intent::Update(id.into(), spec), expected)?
            .registry)
    }
    pub fn remove(&self, id: &str, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self
            .maintain(Channel::LocalCli, Intent::Remove(id.into()), expected)?
            .registry)
    }
    pub fn reset(&self, expected: Option<u64>) -> Result<RegistryData> {
        Ok(self.maintain(Channel::LocalCli, Intent::Reset, expected)?.registry)
    }
}
