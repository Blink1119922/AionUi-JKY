use super::{service::TaskCenter, types::*};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const SCHED_S_TASK_HAS_NOT_RUN: i64 = 267011;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub level: HealthLevel,
    pub status: String,
    pub summary: String,
    #[serde(default, alias = "last_run_at")]
    pub last_run_at: Option<String>,
    #[serde(default, alias = "next_run_at")]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub alerts: Vec<String>,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub details: Value,
    #[serde(default, alias = "scheduled_tasks")]
    pub scheduled_tasks: Vec<Value>,
}
impl Reading {
    pub fn new(level: HealthLevel, status: &str, summary: impl Into<String>) -> Self {
        Self {
            level,
            status: status.to_string(),
            summary: summary.into(),
            last_run_at: None,
            next_run_at: None,
            alerts: vec![],
            running: status.eq_ignore_ascii_case("running"),
            details: Value::Null,
            scheduled_tasks: vec![],
        }
    }
    pub fn error(e: TaskError) -> Self {
        let mut r = Self::new(
            if e.code == "ISOLATED_RUNTIME_FORBIDDEN" {
                HealthLevel::Inactive
            } else {
                HealthLevel::Red
            },
            e.code,
            &e.message,
        );
        r.alerts.push(e.message);
        r.details = json!({"code":e.code});
        r
    }
    fn parse(v: Value) -> Result<Self> {
        let mut r: Self = serde_json::from_value(v.clone())
            .map_err(|e| TaskError::new(502, "BACKGROUND_TASK_PROBE_INVALID", e.to_string()))?;
        r.running |= r.status.eq_ignore_ascii_case("running");
        r.details = v;
        Ok(r)
    }
}

pub(super) fn normalize_scheduled_tasks<'a>(
    live: impl IntoIterator<Item = &'a Value>,
    supplemental: impl IntoIterator<Item = &'a Value>,
) -> Vec<Value> {
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut by_uri = BTreeMap::new();
    let snapshots = live
        .into_iter()
        .map(|task| (task, true))
        .chain(supplemental.into_iter().map(|task| (task, false)));
    for (task, is_live) in snapshots {
        let string = |keys: &[&str]| {
            keys.iter()
                .filter_map(|key| task[*key].as_str().map(str::trim))
                .find(|value| !value.is_empty())
        };
        let path = string(&["taskPath", "task_path"]);
        let name = string(&["taskName", "task_name"]);
        let uri = string(&["uri"])
            .map(str::to_owned)
            .or_else(|| name.map(|name| format!("{}\\{name}", path.unwrap_or_default())));
        let Some(uri) = uri else { continue };
        let uri = uri
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\\");
        if uri.is_empty() {
            continue;
        }
        let index = *by_uri.entry(uri.to_lowercase()).or_insert_with(|| {
            rows.push(Map::from_iter([("uri".to_owned(), json!(format!("\\{uri}")))]));
            rows.len() - 1
        });
        let row = &mut rows[index];
        let state = string(&["state"]);
        let result = ["lastTaskResult", "last_task_result"].into_iter().find_map(|key| {
            let value = &task[key];
            (value.is_number() || value.as_str().is_some_and(|s| !s.trim().is_empty())).then_some(value)
        });
        if let Some(result) = result {
            row.entry("lastTaskResult").or_insert_with(|| result.clone());
        }
        for (key, value) in [
            ("state", state),
            ("taskPath", path),
            ("taskName", name),
            (
                "lastTaskResultHex",
                string(&["lastTaskResultHex", "last_task_result_hex"]),
            ),
        ] {
            if let Some(value) = value {
                row.entry(key).or_insert_with(|| json!(value));
            }
        }
        for (key, aliases, unavailable) in [
            (
                "lastRunAt",
                ["lastRunAt", "last_run_time", "lastRunTime"],
                result.and_then(Value::as_i64) == Some(SCHED_S_TASK_HAS_NOT_RUN),
            ),
            (
                "nextRunAt",
                ["nextRunAt", "next_run_time", "nextRunTime"],
                state.is_some_and(|state| state.eq_ignore_ascii_case("Disabled")),
            ),
        ] {
            let raw = aliases.iter().find_map(|alias| task.get(*alias));
            let time = raw.and_then(Value::as_str).map(str::trim).filter(|time| {
                // Reports can still emit Scheduler dates that Format-Time rejects.
                !time.is_empty()
                    && !time
                        .split_once('-')
                        .is_some_and(|(year, _)| year.len() == 4 && year.parse::<u16>().is_ok_and(|year| year <= 2000))
            });
            if let Some(value) = time {
                row.entry(key).or_insert_with(|| json!(value));
            } else if is_live && (unavailable || raw.is_some_and(Value::is_null)) {
                // Preserve a known absent time when merging an older report.
                row.entry(key).or_insert(Value::Null);
            }
        }
    }
    rows.into_iter()
        .map(|mut row| {
            for key in ["state", "lastRunAt", "nextRunAt", "lastTaskResult"] {
                row.entry(key).or_insert(Value::Null);
            }
            // If the report supplied a hex code, keep it consistent with the merged result.
            if let Some(result) = row["lastTaskResult"].as_i64()
                && let Some(hex) = row.get_mut("lastTaskResultHex")
            {
                *hex = json!(format!("0x{:X}", result as u32));
            }
            Value::Object(row)
        })
        .collect()
}

pub fn scheduled_read(v: Value, missing: Option<HealthLevel>) -> Reading {
    let raw_tasks = v
        .get("scheduledTasks")
        .or_else(|| v.get("scheduled_tasks"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let tasks = normalize_scheduled_tasks(raw_tasks, []);
    let absent = v["missing"].as_array().is_some_and(|v| !v.is_empty()) || tasks.is_empty();
    let mut level = if absent {
        missing.unwrap_or(HealthLevel::Yellow)
    } else {
        HealthLevel::Inactive
    };
    let mut alerts = vec![];
    if absent {
        alerts.push("Scheduled task missing".to_string())
    }
    for t in &tasks {
        let uri = t["uri"].as_str().unwrap_or("");
        let bad_result = t["lastTaskResult"]
            .as_i64()
            .is_some_and(|n| !matches!(n, 0 | 267009 | SCHED_S_TASK_HAS_NOT_RUN));
        let disabled = t["state"] == "Disabled";
        level = level.max(if bad_result || disabled {
            alerts.push(format!("{uri}: {} ({})", t["state"], t["lastTaskResult"]));
            HealthLevel::Yellow
        } else {
            HealthLevel::Green
        });
    }
    let running = v["running"].as_bool().unwrap_or(false);
    let mut r = Reading::new(
        level,
        if running {
            "running"
        } else if absent {
            "missing"
        } else if !alerts.is_empty() {
            "warning"
        } else {
            "ready"
        },
        format!("{} scheduled tasks", tasks.len()),
    );
    r.last_run_at = tasks
        .iter()
        .filter_map(|v| v["lastRunAt"].as_str())
        .max()
        .map(str::to_owned);
    r.next_run_at = tasks
        .iter()
        .filter_map(|v| v["nextRunAt"].as_str())
        .min()
        .map(str::to_owned);
    r.scheduled_tasks = raw_tasks.to_vec();
    r.details = v;
    r.alerts = alerts;
    r
}
async fn freshness(path: &Path, minutes: u64, missing: Option<HealthLevel>) -> Result<Reading> {
    let ioerr = |e: std::io::Error| TaskError::new(502, "BACKGROUND_TASK_FILE_IO", e.to_string());
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Reading::new(
                missing.unwrap_or(HealthLevel::Yellow),
                "missing",
                "Path does not exist",
            ));
        }
        Err(e) => return Err(ioerr(e)),
    };
    let latest = if meta.is_dir() {
        let mut children = tokio::fs::read_dir(path).await.map_err(ioerr)?;
        let mut newest = None;
        while let Some(child) = children.next_entry().await.map_err(ioerr)? {
            let m = child.metadata().await.map_err(ioerr)?;
            if m.is_file() {
                newest = newest.max(Some(m.modified().map_err(ioerr)?));
            }
        }
        match newest {
            Some(t) => t,
            None => {
                return Ok(Reading::new(
                    missing.unwrap_or(HealthLevel::Yellow),
                    "empty",
                    "No receipt files",
                ));
            }
        }
    } else {
        meta.modified().map_err(ioerr)?
    };
    let age = SystemTime::now().duration_since(latest).unwrap_or(Duration::ZERO);
    let stale = age.as_secs() > minutes.saturating_mul(60);
    let mut r = Reading::new(
        if stale { HealthLevel::Yellow } else { HealthLevel::Green },
        if stale { "stale" } else { "fresh" },
        format!("{} minutes since modification", age.as_secs() / 60),
    );
    r.last_run_at = Some(chrono::DateTime::<chrono::Utc>::from(latest).to_rfc3339());
    r.details = json!({"ageSeconds":age.as_secs(),"maxAgeMinutes":minutes});
    Ok(r)
}
pub(super) struct CachedReport {
    command: CommandSpec,
    revision: u64,
    generation: u64,
    finished: Instant,
    report: Result<Arc<Value>>,
}
pub(super) type Reports = BTreeMap<String, CachedReport>;
impl TaskCenter {
    pub(super) async fn probe(
        &self,
        user: &str,
        data: &RegistryData,
        spec: &ProbeSpec,
        since: Instant,
    ) -> Result<Reading> {
        if self.isolated() && !matches!(spec, ProbeSpec::AionuiCron(_) | ProbeSpec::FileFreshness { .. }) {
            return Err(TaskError::isolated());
        }
        match spec {
            ProbeSpec::ReportSelect { source, select_id } => {
                let command = data
                    .sources
                    .get(source)
                    .ok_or_else(|| TaskError::invalid("Missing source"))?;
                let generation = self.cache_generation();
                let mut cache = self.reports.lock().await;
                let fresh = cache.get(source).is_some_and(|c| {
                    c.command == *command
                        && c.revision == data.revision
                        && c.generation == generation
                        && c.finished >= since
                });
                if !fresh {
                    cache.retain(|key, _| data.sources.contains_key(key));
                    let report = self
                        .host
                        .command(command)
                        .await
                        .and_then(|s| parse_json(&s))
                        .map(Arc::new);
                    cache.insert(
                        source.clone(),
                        CachedReport {
                            command: command.clone(),
                            revision: data.revision,
                            generation,
                            finished: Instant::now(),
                            report,
                        },
                    );
                }
                let value = cache[source].report.clone()?;
                drop(cache);
                let item = value["tasks"]
                    .as_array()
                    .and_then(|v| v.iter().find(|t| t["id"] == select_id.as_str()))
                    .ok_or_else(|| {
                        TaskError::new(
                            502,
                            "BACKGROUND_TASK_REPORT_ITEM_MISSING",
                            "Task ID missing in shared report",
                        )
                    })?;
                Reading::parse(item.clone())
            }
            ProbeSpec::Command(c) => Reading::parse(parse_json(&self.host.command(c).await?)?),
            ProbeSpec::ScheduledTask(s) => Ok(scheduled_read(self.host.scheduled(s, None).await?, s.missing_level)),
            ProbeSpec::AionuiCron(s) => Reading::parse(self.cron.status(user, s).await?),
            ProbeSpec::FileFreshness {
                path,
                max_age_minutes,
                missing_level,
            } => {
                let path = Path::new(path);
                if self.isolated() {
                    let root = self.registry.directory.parent().ok_or_else(TaskError::isolated)?;
                    if !path.starts_with(root)
                        || path.components().any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        return Err(TaskError::isolated());
                    }
                    let mut existing = path;
                    while !existing.exists() {
                        existing = existing.parent().ok_or_else(TaskError::isolated)?;
                    }
                    if !existing
                        .canonicalize()
                        .map_err(|_| TaskError::isolated())?
                        .starts_with(root.canonicalize().map_err(|_| TaskError::isolated())?)
                    {
                        return Err(TaskError::isolated());
                    }
                }
                freshness(path, *max_age_minutes, *missing_level).await
            }
        }
    }
}
fn parse_json(raw: &str) -> Result<Value> {
    serde_json::from_str(raw.trim_start_matches('\u{feff}').trim())
        .map_err(|e| TaskError::new(502, "BACKGROUND_TASK_PROBE_INVALID", e.to_string()))
}
