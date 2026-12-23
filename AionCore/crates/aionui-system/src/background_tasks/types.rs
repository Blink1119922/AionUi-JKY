use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HealthLevel {
    #[default]
    Inactive,
    Green,
    Yellow,
    Red,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleSelector {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_level: Option<HealthLevel>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CronSelector {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProbeSpec {
    ReportSelect {
        source: String,
        select_id: String,
    },
    ScheduledTask(ScheduleSelector),
    AionuiCron(CronSelector),
    Command(CommandSpec),
    FileFreshness {
        path: String,
        max_age_minutes: u64,
        missing_level: Option<HealthLevel>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionTarget {
    ScheduledTask(ScheduleSelector),
    AionuiCron(CronSelector),
    Command(CommandSpec),
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm_warning: Option<String>,
    #[serde(flatten)]
    pub target: ActionTarget,
}
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    RunNow,
    Pause,
    Resume,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Scheduled,
    Resident,
    OnDemand,
}

fn default_enabled() -> bool {
    true
}

fn deserialize_description<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskSpec {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "deserialize_description",
        skip_serializing_if = "String::is_empty"
    )]
    pub description: String,
    #[serde(default)]
    pub mode: Mode,
    pub probes: Vec<ProbeSpec>,
    #[serde(default)]
    pub actions: BTreeMap<Action, ActionSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistryData {
    pub schema_version: u32,
    pub revision: u64,
    pub updated_at: String,
    pub sources: BTreeMap<String, CommandSpec>,
    pub tasks: Vec<TaskSpec>,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct TaskError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}
impl TaskError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(400, "BACKGROUND_TASK_INVALID", message)
    }
    pub fn missing() -> Self {
        Self::new(404, "BACKGROUND_TASK_NOT_FOUND", "Background task not found")
    }
    pub fn isolated() -> Self {
        Self::new(
            403,
            "ISOLATED_RUNTIME_FORBIDDEN",
            "Host operations are disabled in this isolated runtime",
        )
    }
}
pub type Result<T> = std::result::Result<T, TaskError>;
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
