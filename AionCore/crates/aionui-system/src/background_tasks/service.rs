use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use super::host::{BackgroundTaskHost, CronHost};
use super::probe::{Reading, Reports, normalize_scheduled_tasks};
use super::registry::{Registry, Stamp};
use super::types::*;
use serde_json::{Value, json};
use tokio::sync::Mutex;

const TTL: Duration = Duration::from_secs(30);
#[derive(Clone)]
struct Snapshot {
    user: String,
    revision: u64,
    stamp: Stamp,
    finished: Instant,
    last_full_refresh: Instant,
    refreshed_task: Option<String>,
    overview: Value,
    details: BTreeMap<String, Value>,
}

pub struct TaskCenter {
    pub registry: Registry,
    pub(super) host: Arc<dyn BackgroundTaskHost>,
    pub(super) cron: Arc<dyn CronHost>,
    isolated: bool,
    cache: StdMutex<Option<Arc<Snapshot>>>,
    refresh: Mutex<()>,
    pub(super) reports: Mutex<Reports>,
    summary_refresh: std::sync::atomic::AtomicBool,
    acting: StdMutex<std::collections::HashSet<String>>,
}

impl TaskCenter {
    pub fn new(registry: Registry, host: Arc<dyn BackgroundTaskHost>, cron: Arc<dyn CronHost>, isolated: bool) -> Self {
        Self {
            registry,
            host,
            cron,
            isolated,
            cache: Default::default(),
            refresh: Default::default(),
            reports: Default::default(),
            summary_refresh: Default::default(),
            acting: Default::default(),
        }
    }
    pub(super) fn cache_generation(&self) -> u64 {
        self.registry.generation.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) fn isolated(&self) -> bool {
        self.isolated
    }
    async fn sample(&self, user: &str, data: &RegistryData, spec: &TaskSpec, since: Instant) -> (Value, Value) {
        let mut readings = vec![];
        if spec.enabled {
            for p in &spec.probes {
                let reading = self.probe(user, data, p, since).await.unwrap_or_else(Reading::error);
                readings.push(reading);
            }
        }
        let disabled = Reading::new(HealthLevel::Inactive, "disabled", "Task monitoring is disabled");
        // For equal health levels keep the richer report_select item from the first probe.
        let winner = readings
            .iter()
            .rev()
            .max_by_key(|reading| reading.level)
            .unwrap_or(&disabled);
        let actions: BTreeMap<_, _> = spec
            .actions
            .iter()
            .map(|(key, binding)| {
                let available =
                    spec.enabled && (!self.isolated() || matches!(binding.target, ActionTarget::AionuiCron(_)));
                (
                    *key,
                    json!({
                        "available": available,
                        "requiresConfirm": binding.confirm_warning.is_some(),
                        "confirmWarning": binding.confirm_warning
                    }),
                )
            })
            .collect();
        let alerts: Vec<_> = readings.iter().flat_map(|r| &r.alerts).collect();
        fn timestamp(raw: &str) -> Option<(chrono::DateTime<chrono::FixedOffset>, &str)> {
            chrono::DateTime::parse_from_rfc3339(raw).ok().map(|time| (time, raw))
        }
        let last = readings
            .iter()
            .filter_map(|r| r.last_run_at.as_deref().and_then(timestamp))
            .max()
            .map(|(_, raw)| raw);
        let next = readings
            .iter()
            .filter_map(|r| r.next_run_at.as_deref().and_then(timestamp))
            .min()
            .map(|(_, raw)| raw);
        let status = json!({"id":spec.id,"name":spec.name,"description":spec.description,"mode":spec.mode,"enabled":spec.enabled,
            "level":winner.level,"status":winner.status,"summary":winner.summary,"lastRunAt":last,"nextRunAt":next,
            "alerts":alerts,"actions":actions,"details":winner.details});
        let mut detail = status.clone();
        detail["spec"] = json!(spec);
        let probes = spec.probes.iter().zip(&readings);
        detail["probeResults"] = json!(
            probes
                .clone()
                .map(|(p, r)| json!({"probe":p,"result":r}))
                .collect::<Vec<_>>()
        );
        let (live, supplemental): (Vec<_>, Vec<_>) =
            probes.partition(|(probe, _)| matches!(probe, ProbeSpec::ScheduledTask(_)));
        detail["scheduledTasks"] = json!(normalize_scheduled_tasks(
            live.into_iter().flat_map(|(_, reading)| &reading.scheduled_tasks),
            supplemental
                .into_iter()
                .flat_map(|(_, reading)| &reading.scheduled_tasks),
        ));
        (status, detail)
    }
    fn cached(&self, user: &str, rev: u64, stamp: Stamp) -> Option<Arc<Snapshot>> {
        self.cache
            .lock()
            .expect("cache")
            .as_ref()
            .filter(|s| s.user == user && s.revision == rev && s.stamp == stamp)
            .cloned()
    }
    async fn snapshot(&self, user: &str, force: bool, only: Option<&str>) -> Result<Arc<Snapshot>> {
        let requested = Instant::now();
        let (data, stamp) = self.registry.view()?;
        if !force
            && let Some(snapshot) = self.cached(user, data.revision, stamp)
            && snapshot.last_full_refresh.elapsed() < TTL
        {
            return Ok(snapshot);
        }
        // A request for stale data may return immediately while another caller refreshes it.
        let _single = match self.refresh.try_lock() {
            Ok(v) => v,
            Err(_) => {
                if !force && let Some(snapshot) = self.cached(user, data.revision, stamp) {
                    return Ok(snapshot);
                }
                self.refresh.lock().await
            }
        };
        let (data, stamp) = self.registry.view()?;
        if let Some(s) = self.cached(user, data.revision, stamp)
            && ((s.finished >= requested && (s.refreshed_task.is_none() || s.refreshed_task.as_deref() == only))
                || (!force && s.last_full_refresh.elapsed() < TTL))
        {
            return Ok(s);
        }
        let generation = self.registry.generation.load(std::sync::atomic::Ordering::Acquire);
        let previous = self.cached(user, data.revision, stamp);
        let mut details = BTreeMap::new();
        let since = if force {
            requested
        } else {
            requested.checked_sub(TTL).unwrap_or(requested)
        };
        let mut tasks = vec![];
        let mut overall = HealthLevel::Inactive;
        let mut counts = BTreeMap::from([
            ("total", data.tasks.len()),
            ("inactive", 0),
            ("green", 0),
            ("yellow", 0),
            ("red", 0),
        ]);
        for spec in &data.tasks {
            let retained = only.filter(|id| *id != spec.id).and(previous.as_ref()).and_then(|s| {
                let status = s.overview["tasks"].as_array()?.iter().find(|t| t["id"] == spec.id)?;
                Some((status.clone(), s.details.get(&spec.id)?.clone()))
            });
            let (status, detail) = match retained {
                Some(pair) => pair,
                None => self.sample(user, &data, spec, since).await,
            };
            let level: HealthLevel = serde_json::from_value(status["level"].clone()).expect("serialized level");
            let key = match level {
                HealthLevel::Inactive => "inactive",
                HealthLevel::Green => "green",
                HealthLevel::Yellow => "yellow",
                HealthLevel::Red => "red",
            };
            *counts.get_mut(key).expect("all levels") += 1;
            overall = overall.max(level);
            details.insert(spec.id.clone(), detail);
            tasks.push(status);
        }
        let overview = json!({"schemaVersion":1,"revision":data.revision,"generatedAt":now(),"overallLevel":overall,"counts":counts,"tasks":tasks});
        let finished = Instant::now();
        let partial = only.filter(|_| previous.is_some());
        let s = Arc::new(Snapshot {
            user: user.to_owned(),
            revision: data.revision,
            stamp,
            finished,
            refreshed_task: partial.map(str::to_owned),
            last_full_refresh: if partial.is_some() {
                previous.as_ref().expect("previous snapshot").last_full_refresh
            } else {
                finished
            },
            overview,
            details,
        });
        let mut cache = self.cache.lock().expect("cache");
        if generation == self.registry.generation.load(std::sync::atomic::Ordering::Acquire) {
            *cache = Some(s.clone());
        }
        Ok(s)
    }
    pub async fn status(&self, user: &str, force: bool) -> Result<Value> {
        Ok(self.snapshot(user, force, None).await?.overview.clone())
    }
    pub async fn refresh(&self, user: &str, id: Option<&str>) -> Result<Value> {
        if let Some(id) = id {
            self.registry.read()?.task(id)?;
        }
        Ok(self.snapshot(user, true, id).await?.overview.clone())
    }
    pub async fn summary(self: &Arc<Self>, user: &str) -> Result<Value> {
        use std::sync::atomic::Ordering;
        let (data, stamp) = self.registry.view()?;
        let snapshot = self.cached(user, data.revision, stamp);
        let stale = snapshot.as_ref().is_none_or(|s| s.last_full_refresh.elapsed() >= TTL);
        if stale && !self.summary_refresh.swap(true, Ordering::AcqRel) {
            let center = self.clone();
            let user = user.to_owned();
            tokio::spawn(async move {
                let result = center.snapshot(&user, false, None).await;
                center.summary_refresh.store(false, Ordering::Release);
                if let Err(e) = result {
                    tracing::warn!(code = e.code, "Background task summary refresh failed");
                }
            });
        }
        if let Some(s) = snapshot {
            let v = &s.overview;
            return Ok(
                json!({"overallLevel":v["overallLevel"],"counts":v["counts"],"generatedAt":v["generatedAt"],"stale":stale}),
            );
        }
        let total = data.tasks.len();
        Ok(
            json!({"overallLevel":HealthLevel::Inactive,"counts":{"total":total,"inactive":total,"green":0,"red":0,"yellow":0},"generatedAt":null,"stale":true}),
        )
    }
    pub async fn detail(&self, user: &str, id: &str) -> Result<Value> {
        self.registry.read()?.task(id)?;
        let mut d = self
            .snapshot(user, false, None)
            .await?
            .details
            .get(id)
            .cloned()
            .ok_or_else(TaskError::missing)?;
        d["recentRuns"] = json!(self.history(id)?);
        Ok(d)
    }
    fn audit_file(&self, id: &str) -> std::path::PathBuf {
        self.registry.directory.join("runs").join(format!("task-{id}.json"))
    }
    fn history(&self, id: &str) -> Result<Vec<Value>> {
        match std::fs::read(self.audit_file(id)) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(audit_err),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(audit_err(e)),
        }
    }
    fn record(&self, id: &str, entry: Value) -> Result<()> {
        use std::io::Write;
        let path = self.audit_file(id);
        let dir = path.parent().expect("audit directory");
        std::fs::create_dir_all(dir).map_err(audit_err)?;
        let mut history = self.history(id)?;
        history.retain(|value| value["runId"] != entry["runId"]);
        history.insert(0, entry);
        history.truncate(20);
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(audit_err)?;
        temp.write_all(&serde_json::to_vec(&history).map_err(audit_err)?)
            .map_err(audit_err)?;
        temp.persist(&path).map_err(audit_err)?;
        Ok(())
    }
    pub async fn action(&self, user: &str, id: &str, action: Action, confirm: bool) -> Result<Value> {
        let data = self.registry.read()?;
        let spec = data.task(id)?;
        let binding = spec
            .actions
            .get(&action)
            .ok_or_else(|| TaskError::new(409, "BACKGROUND_TASK_ACTION_NOT_BOUND", "Action is not bound"))?;
        if !matches!(binding.target, ActionTarget::AionuiCron(_)) && self.isolated() {
            return Err(TaskError::isolated());
        }
        if !spec.enabled {
            return Err(TaskError::new(409, "BACKGROUND_TASK_DISABLED", "Task is disabled"));
        }
        if !self.acting.lock().expect("action lock").insert(id.to_owned()) {
            return Err(already_running());
        }
        let _claim = ActionClaim(self, id);
        let current = match &binding.target {
            ActionTarget::ScheduledTask(s) => self.host.scheduled(s, None).await?,
            ActionTarget::AionuiCron(s) => self.cron.status(user, s).await?,
            ActionTarget::Command(_) => {
                let since = Instant::now();
                let mut running = false;
                for probe in &spec.probes {
                    let r = self.probe(user, &data, probe, since).await?;
                    running |= r.running;
                }
                json!({"running":running})
            }
        };
        if action == Action::RunNow && current["running"] == true {
            return Err(already_running());
        }
        if !confirm && let Some(warning) = &binding.confirm_warning {
            let mut e = TaskError::new(428, "BACKGROUND_TASK_CONFIRMATION_REQUIRED", warning);
            e.details = Some(json!({"warning":warning,"currentState":current}));
            return Err(e);
        }
        let run_id = uuid::Uuid::now_v7().to_string();
        let started = now();
        self.record(
            id,
            json!({"taskId":id,"runId":run_id,"action":action,"at":started,"state":"started"}),
        )?;
        let result = match &binding.target {
            ActionTarget::ScheduledTask(s) => self.host.scheduled(s, Some(action)).await.and_then(|v| {
                if v["alreadyRunning"] == true {
                    Err(already_running())
                } else {
                    Ok(v)
                }
            }),
            ActionTarget::AionuiCron(s) => self.cron.action(user, s, action).await,
            ActionTarget::Command(c) => self
                .host
                .command_action(c)
                .await
                .map(|v| json!({"output":v.chars().take(4096).collect::<String>()})),
        };
        {
            let mut cache = self.cache.lock().expect("cache");
            self.registry
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            *cache = None;
        }
        let receipt = json!({"taskId":id,"runId":run_id,"action":action,"startedAt":started,"at":now(),"state":"finished","success":result.is_ok(),
            "output":result.as_ref().ok(),"error":result.as_ref().err().map(|e|json!({"code":e.code,"message":e.message}))});
        if let Err(mut error) = self.record(id, receipt.clone()) {
            error.code = "BACKGROUND_TASK_AUDIT_INCOMPLETE";
            error.message = "Host action finished; its final audit could not be saved".into();
            error.details = Some(json!({"runId":run_id,"actionSucceeded":result.is_ok()}));
            return Err(error);
        }
        result.map(|_| receipt)
    }
}

fn audit_err(e: impl std::fmt::Display) -> TaskError {
    TaskError::new(500, "BACKGROUND_TASK_AUDIT_IO", e.to_string())
}
pub fn already_running() -> TaskError {
    TaskError::new(409, "BACKGROUND_TASK_ALREADY_RUNNING", "Task is already running")
}
struct ActionClaim<'a>(&'a TaskCenter, &'a str);
impl Drop for ActionClaim<'_> {
    fn drop(&mut self) {
        self.0.acting.lock().expect("action lock").remove(self.1);
    }
}
