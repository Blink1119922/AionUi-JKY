use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use aionui_api_types::TaskReviewSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::context_governance::has_fix_prefix;
use crate::error::TeamError;
use crate::scheduler::TeammateManager;
use crate::service::TeamSessionService;
use crate::task_board::TaskUpdate;
use crate::types::{TaskStatus, TeamAgent, TeamTask, TeammateRole};

pub const REVIEW_SOURCES_DIR_ENV: &str = "AIONUI_REVIEW_SOURCES_DIR";
pub const REVIEW_SOURCE_MISSING_ERROR_CODE: &str = "TEAM_REVIEW_SOURCE_MISSING";
pub const REVIEW_SAME_VENDOR_ERROR_CODE: &str = "TEAM_REVIEW_SAME_VENDOR_FORBIDDEN";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelVendor {
    OpenAi,
    Google,
    Anthropic,
}

impl ModelVendor {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Google => "google",
            Self::Anthropic => "anthropic",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "google" => Some(Self::Google),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VendorResolutionError {
    UnknownModel { model: String, backend: String },
    MissingModelAndUnknownBackend { backend: String },
    FactsUnavailable { model: Option<String>, backend: String },
}

impl VendorResolutionError {
    fn model_and_backend(&self) -> (Option<&str>, &str) {
        match self {
            Self::UnknownModel { model, backend } => (Some(model), backend),
            Self::MissingModelAndUnknownBackend { backend } => (None, backend),
            Self::FactsUnavailable { model, backend } => (model.as_deref(), backend),
        }
    }
}

#[derive(Debug)]
pub(crate) struct RuntimeVendor {
    pub(crate) vendor: ModelVendor,
    model: Option<String>,
    backend: String,
}

fn usable_model(model: &str) -> Option<&str> {
    let model = model.trim();
    if model.is_empty()
        || matches!(
            model.to_ascii_lowercase().as_str(),
            "default" | "auto" | "inherit" | "unspecified" | "none"
        )
    {
        None
    } else {
        Some(model)
    }
}

fn effective_backend<'a>(backend: &'a str, conversation_type: Option<&'a str>) -> &'a str {
    let backend = backend.trim();
    if backend.is_empty() || backend.eq_ignore_ascii_case("acp") {
        conversation_type
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .unwrap_or(backend)
    } else {
        backend
    }
}

fn is_openai_o_series(slug: &str) -> bool {
    let mut bytes = slug.bytes();
    bytes.next() == Some(b'o')
        && matches!(bytes.next(), Some(b'1'..=b'9'))
        && matches!(bytes.next(), None | Some(b'0'..=b'9' | b'-' | b'.' | b'_'))
}

pub(crate) fn classify_runtime_vendor(
    explicit_model: Option<&str>,
    backend: &str,
    conversation_type: Option<&str>,
) -> Result<ModelVendor, VendorResolutionError> {
    if let Some(model) = explicit_model.and_then(usable_model) {
        let raw = model.to_ascii_lowercase();
        let slug = raw.rsplit(['/', ':']).next().unwrap_or(raw.as_str());
        if slug.starts_with("gemini") || raw.starts_with("gemini") {
            return Ok(ModelVendor::Google);
        }
        if ["claude", "opus", "sonnet", "haiku"]
            .into_iter()
            .any(|prefix| slug.starts_with(prefix))
        {
            return Ok(ModelVendor::Anthropic);
        }
        if slug.starts_with("gpt") || slug.starts_with("codex") || is_openai_o_series(slug) {
            return Ok(ModelVendor::OpenAi);
        }
        return Err(VendorResolutionError::UnknownModel {
            model: model.to_owned(),
            backend: backend.to_owned(),
        });
    }

    let backend = effective_backend(backend, conversation_type);
    match backend.to_ascii_lowercase().as_str() {
        "codex" => Ok(ModelVendor::OpenAi),
        "antigravity" => Ok(ModelVendor::Google),
        "claude" => Ok(ModelVendor::Anthropic),
        _ => Err(VendorResolutionError::MissingModelAndUnknownBackend {
            backend: backend.to_owned(),
        }),
    }
}

pub(crate) async fn resolve_agent_runtime_vendor(
    service: Option<&TeamSessionService>,
    agent: &TeamAgent,
) -> Result<RuntimeVendor, VendorResolutionError> {
    let roster_model = usable_model(&agent.model);
    let facts = match service {
        Some(service) => service
            .conversation_model_facts_for_review(&agent.conversation_id)
            .await
            .map_err(|_| VendorResolutionError::FactsUnavailable {
                model: roster_model.map(str::to_owned),
                backend: agent.backend.clone(),
            })?,
        None => Default::default(),
    };
    let model = facts
        .confirmed_model_id
        .as_deref()
        .and_then(usable_model)
        .or_else(|| facts.runtime_seed_model_id.as_deref().and_then(usable_model))
        .or(roster_model);
    let vendor = classify_runtime_vendor(model, &agent.backend, agent.conversation_type.as_deref())?;
    Ok(RuntimeVendor {
        vendor,
        model: model.map(str::to_owned),
        backend: agent.backend.clone(),
    })
}

fn has_review_prefix(subject: &str) -> bool {
    const PREFIX: &str = "[review]";

    let mut rest = subject.trim();
    while let Some(after_at) = rest.strip_prefix('@') {
        let token_len = after_at.find(char::is_whitespace).unwrap_or(after_at.len());
        if token_len == 0 {
            break;
        }
        rest = after_at[token_len..].trim_start();
    }
    rest.get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        && has_fix_prefix(&format!("[fix]{}", &rest[PREFIX.len()..]))
}

pub(crate) fn is_review_fields(subject: &str, metadata: Option<&Value>) -> bool {
    metadata
        .and_then(|metadata| metadata.get("review"))
        .is_some_and(|review| !review.is_null())
        || has_review_prefix(subject)
}

pub(crate) fn is_review_task(task: &TeamTask) -> bool {
    is_review_fields(&task.subject, task.metadata.as_ref())
}

pub(crate) fn merge_task_metadata(previous: Option<Value>, patch: &Value) -> Value {
    let Some(patch) = patch.as_object() else {
        return patch.clone();
    };
    let mut result = match previous {
        Some(Value::Object(previous)) => previous,
        _ => Default::default(),
    };

    for (key, value) in patch {
        if value.is_null() && matches!(key.as_str(), "review_gate_reason" | "rejected_owner") {
            result.remove(key);
        } else if key == "write_vendors"
            && let Some(additions) = value.as_array()
            && let Some(existing) = result.get_mut(key)
        {
            if let Some(existing) = existing.as_array_mut() {
                for vendor in additions {
                    if !existing.contains(vendor) {
                        existing.push(vendor.clone());
                    }
                }
            }
        } else {
            result.insert(key.clone(), value.clone());
        }
    }
    Value::Object(result)
}

pub(crate) fn write_vendor_patch(resolution: Result<RuntimeVendor, VendorResolutionError>) -> Value {
    match resolution {
        Ok(runtime) => json!({ "write_vendors": [runtime.vendor.as_str()] }),
        Err(_) => json!({ "write_vendor_unconfirmed": true }),
    }
}

pub(crate) fn review_gate_patch(gate: &str) -> Value {
    json!({
        "review_gate": gate,
        "review_gate_reason": null,
        "rejected_owner": null,
    })
}

pub(crate) fn rejected_review_update(owner: &str, reason: &str) -> TaskUpdate {
    TaskUpdate {
        owner: Some(String::new()),
        metadata: Some(json!({
            "review_gate": "rejected",
            "review_gate_reason": reason,
            "rejected_owner": owner,
        })),
        ..Default::default()
    }
}

pub(crate) fn rejection_notice(task_id: &str, owner: &str, reason: &str) -> String {
    format!(
        "审查单 #{task_id} 未唤醒工位「{owner}」，已清空 owner。{reason} \
         请改派其他独立厂商工位或补齐来源。"
    )
}

pub(crate) fn has_incomplete_blockers(blocked_by: &[String], all_tasks: &[TeamTask]) -> bool {
    blocked_by.iter().any(|id| {
        all_tasks
            .iter()
            .find(|task| task.id == *id)
            .is_none_or(|task| task.status != TaskStatus::Completed)
    })
}

fn review_error(code: &'static str, review_id: &str, message: String, mut details: Value) -> TeamError {
    details["code"] = json!(code);
    details["review_task_id"] = json!((!review_id.is_empty()).then_some(review_id));
    TeamError::ReviewGuardRejected {
        code,
        message: format!("【跨厂商审查门禁】{message}"),
        details: Some(details),
    }
}

fn missing(review_id: &str, message: String, details: Value) -> TeamError {
    review_error(REVIEW_SOURCE_MISSING_ERROR_CODE, review_id, message, details)
}

pub(crate) fn missing_reviewer(review_id: &str, owner: &str) -> TeamError {
    missing(
        review_id,
        format!("无法确认审查工位「{owner}」。请指定团队中实际存在的工位 slot_id。"),
        json!({ "field": "owner", "reviewer_slot_id": owner }),
    )
}

pub(crate) fn incomplete_review_blockers(review_id: &str) -> TeamError {
    missing(
        review_id,
        "审查任务的前置依赖尚未全部完成，请检查 blocked_by。".into(),
        json!({ "field": "blocked_by" }),
    )
}

fn sources_directory() -> Option<PathBuf> {
    std::env::var(REVIEW_SOURCES_DIR_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn insert_vendors(value: &Value, vendors: &mut BTreeSet<ModelVendor>) -> Result<(), ()> {
    for entry in value.as_array().ok_or(())? {
        vendors.insert(entry.as_str().and_then(ModelVendor::parse).ok_or(())?);
    }
    Ok(())
}

fn parse_external_vendors(bytes: &[u8]) -> Result<BTreeSet<ModelVendor>, ()> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    let object = value.as_object().ok_or(())?;
    let mut vendors = BTreeSet::new();
    if let Some(vendor) = object.get("vendor") {
        vendors.insert(vendor.as_str().and_then(ModelVendor::parse).ok_or(())?);
    }
    for key in ["vendors", "write_vendors"] {
        if let Some(entries) = object.get(key) {
            insert_vendors(entries, &mut vendors)?;
        }
    }
    if object.contains_key("model") || object.contains_key("backend") {
        let model = object.get("model").map(|value| value.as_str().ok_or(())).transpose()?;
        let backend = object
            .get("backend")
            .map(|value| value.as_str().ok_or(()))
            .transpose()?
            .unwrap_or_default();
        vendors.insert(classify_runtime_vendor(model, backend, None).map_err(|_| ())?);
    }
    if vendors.is_empty() { Err(()) } else { Ok(vendors) }
}

async fn read_external_vendors(directory: &Path, id: &str) -> Result<Option<BTreeSet<ModelVendor>>, ()> {
    if id.is_empty() || id == "." || id.contains("..") || id.contains(['/', '\\', ':', '\0']) {
        return Err(());
    }
    let bytes = match tokio::fs::read(directory.join(format!("{id}.json"))).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match tokio::fs::read(directory.join(id).join("manifest.json")).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(()),
            }
        }
        Err(_) => return Err(()),
    };
    parse_external_vendors(&bytes).map(Some)
}

fn add_sources(sources: &mut BTreeMap<ModelVendor, BTreeSet<String>>, label: String, vendors: BTreeSet<ModelVendor>) {
    for vendor in vendors {
        sources.entry(vendor).or_default().insert(label.clone());
    }
}

async fn collect_review_sources(
    review_id: &str,
    metadata: Option<&Value>,
    tasks: &[TeamTask],
) -> Result<BTreeMap<ModelVendor, BTreeSet<String>>, TeamError> {
    let review = match metadata
        .and_then(|metadata| metadata.get("review"))
        .filter(|value| !value.is_null())
    {
        Some(review) => serde_json::from_value::<TaskReviewSpec>(review.clone()).map_err(|_| {
            missing(
                review_id,
                "review 来源字段无效，请检查 review.of_tasks 或 review.external_run_ids。".into(),
                json!({ "field": "review" }),
            )
        })?,
        None => TaskReviewSpec::default(),
    };
    let of_tasks = review.of_tasks.iter().map(|id| id.trim()).filter(|id| !id.is_empty());
    let external_ids = review
        .external_run_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty());
    if of_tasks.clone().next().is_none() && external_ids.clone().next().is_none() {
        return Err(missing(
            review_id,
            "缺少 review.of_tasks（被审实现任务 ID 列表）或 review.external_run_ids。".into(),
            json!({ "field": "review.of_tasks" }),
        ));
    }

    let directory = sources_directory();
    let mut sources = BTreeMap::new();
    for id in external_ids {
        let Some(directory) = directory.as_deref() else {
            return Err(missing(
                review_id,
                format!("缺少 {REVIEW_SOURCES_DIR_ENV}，无法核验 external_run_ids（{id}）。"),
                json!({ "field": REVIEW_SOURCES_DIR_ENV, "external_run_id": id }),
            ));
        };
        let vendors = read_external_vendors(directory, id)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                missing(
                    review_id,
                    format!("缺少 external_run_ids（{id}）的有效外部来源依据。"),
                    json!({ "field": "review.external_run_ids", "external_run_id": id }),
                )
            })?;
        add_sources(&mut sources, format!("external_run_ids:{id}"), vendors);
    }

    for id in of_tasks {
        if id == review_id {
            return Err(missing(
                review_id,
                "review.of_tasks 不能指向审查任务自身。".into(),
                json!({ "field": "review.of_tasks", "task_id": id }),
            ));
        }
        let task = tasks
            .iter()
            .find(|task| task.id == id && task.status != TaskStatus::Deleted)
            .ok_or_else(|| {
                missing(
                    review_id,
                    format!("review.of_tasks 中的任务 #{id} 不存在。"),
                    json!({ "field": "review.of_tasks", "task_id": id }),
                )
            })?;
        let unconfirmed = || {
            missing(
                review_id,
                format!("任务 #{id} 存在未确认的编写厂商来源，请检查 write_vendors。"),
                json!({ "field": "write_vendors", "task_id": id }),
            )
        };
        let mut vendors = BTreeSet::new();
        if let Some(metadata) = task.metadata.as_ref() {
            if metadata.get("write_vendor_unconfirmed").and_then(Value::as_bool) == Some(true) {
                return Err(unconfirmed());
            }
            if let Some(value) = metadata.get("write_vendors") {
                insert_vendors(value, &mut vendors).map_err(|()| unconfirmed())?;
            }
        }
        if let Some(directory) = directory.as_deref()
            && let Some(external) = read_external_vendors(directory, id).await.map_err(|()| unconfirmed())?
        {
            vendors.extend(external);
        }
        if vendors.is_empty() {
            return Err(missing(
                review_id,
                format!(
                    "被审任务 #{id}「{}」缺少服务端编写厂商记录 write_vendors。",
                    task.subject
                ),
                json!({ "field": "write_vendors", "task_id": id }),
            ));
        }
        if task.status != TaskStatus::Completed {
            return Err(missing(
                review_id,
                format!("review.of_tasks 中的被审任务 #{id} 尚未完成。"),
                json!({ "field": "review.of_tasks", "task_id": id, "status": task.status }),
            ));
        }
        add_sources(&mut sources, format!("#{id}"), vendors);
    }
    Ok(sources)
}

async fn verify_review(
    service: Option<&TeamSessionService>,
    reviewer: &TeamAgent,
    review_id: &str,
    metadata: Option<&Value>,
    tasks: &[TeamTask],
) -> Result<(), TeamError> {
    let sources = collect_review_sources(review_id, metadata, tasks).await?;
    let runtime = resolve_agent_runtime_vendor(service, reviewer).await.map_err(|error| {
        let (model, backend) = error.model_and_backend();
        let slot = &reviewer.slot_id;
        missing(
            review_id,
            format!(
                "无法确认审查工位「{}」（{slot}）的实际运行时模型厂商（model={}, backend={backend}）。",
                reviewer.name,
                model.unwrap_or("<缺失>")
            ),
            json!({ "field": "reviewer_vendor", "reviewer_slot_id": slot, "model": model, "backend": backend }),
        )
    })?;
    if let Some(conflicts) = sources.get(&runtime.vendor) {
        let slot = &reviewer.slot_id;
        let vendor = runtime.vendor.as_str();
        let model = runtime.model.as_deref().unwrap_or("<缺失>");
        let backend = &runtime.backend;
        let labels = conflicts.iter().map(String::as_str).collect::<Vec<_>>().join("、");
        return Err(review_error(
            REVIEW_SAME_VENDOR_ERROR_CODE,
            review_id,
            format!(
                "来源 {labels} 包含 {vendor} 编写的代码，审查工位「{slot}」当前实际运行模型厂商同为 \
                 {vendor}（model={model}, backend={backend}）。禁止同厂商自审，请改派其他独立厂商工位。"
            ),
            json!({
                "reviewer_slot_id": slot,
                "vendor": vendor,
                "model": runtime.model,
                "backend": backend,
                "conflicting_sources": conflicts,
            }),
        ));
    }
    Ok(())
}

pub(crate) async fn verify_review_assignment(
    scheduler: &TeammateManager,
    service: Option<&TeamSessionService>,
    owner: &str,
    review_id: &str,
    metadata: Option<&Value>,
    tasks: &[TeamTask],
) -> Result<(), TeamError> {
    if matches!(owner, "user" | "*") {
        return Err(missing_reviewer(review_id, owner));
    }
    let reviewer = scheduler
        .get_agent(owner)
        .await
        .map_err(|_| missing_reviewer(review_id, owner))?;
    verify_review(service, &reviewer, review_id, metadata, tasks).await
}

pub(crate) async fn verify_slot_active_review_tasks_before_wake(
    service: Option<&TeamSessionService>,
    agent: &TeamAgent,
    tasks: &[TeamTask],
    content: &str,
) -> Result<(), TeamError> {
    let fix_task = if agent.role == TeammateRole::Teammate
        && agent.context_governance.awaiting_context_reset
        && has_fix_prefix(content)
    {
        agent.context_governance.completed_module_task_id.as_deref()
    } else {
        None
    };
    for task in tasks {
        let active = task.owner.as_deref() == Some(agent.slot_id.as_str())
            && !matches!(task.status, TaskStatus::Completed | TaskStatus::Deleted);
        let continuing = fix_task == Some(task.id.as_str()) && task.status != TaskStatus::Deleted;
        if (active || continuing) && is_review_task(task) {
            verify_review(service, agent, &task.id, task.metadata.as_ref(), tasks).await?;
            if has_incomplete_blockers(&task.blocked_by, tasks) {
                return Err(incomplete_review_blockers(&task.id));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "review_guard_tests.rs"]
mod tests;
