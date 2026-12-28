//! Owner-only orchestration for external preferences, SQLite skill bindings and audit evidence.
mod audit;
mod cold;
mod plan;
mod store;
mod usage;
pub(crate) use usage::UsageBuffer;

mod routes;
use aionui_assistant::{
    AssistantService,
    service::governance::{SkillChange, SkillSet, resolve_effective_skill_set},
};
use aionui_common::{now_ms, user_dir_name};
use aionui_extension::skill_service::{catalog_manifest, parse_frontmatter_fields, refresh_user_skill_descriptions};
use anyhow::{Context, Result};
use audit::Audit;
use plan::{Action, Catalog};
pub(super) use routes::routes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap as Map, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use store::*;

type Names = BTreeSet<String>;
const ROLES: [&str; 4] = ["controller", "executor", "scout", "specialist"];
fn protected(n: &str) -> bool {
    ["shared-memory", "handoff"].iter().any(|p| p.eq_ignore_ascii_case(n))
}
fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}
#[derive(Debug)]
enum Failure {
    Invalid(String),
    LocalOnly,
    Conflict(&'static str, Value),
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::LocalOnly => f.write_str("Local desktop only"),
            Self::Conflict(code, _) => f.write_str(code),
        }
    }
}
impl std::error::Error for Failure {}
fn conflict(code: &'static str, detail: Value) -> anyhow::Error {
    Failure::Conflict(code, detail).into()
}
fn bad(msg: &str) -> anyhow::Error {
    Failure::Invalid(msg.into()).into()
}

pub(super) struct SkillGovernanceService {
    pool: sqlx::SqlitePool,
    root: PathBuf,
    builtin: PathBuf,
    local: bool,
    assistants: Arc<AssistantService>,
    usage: Arc<UsageBuffer>,
    deferred_exports: std::sync::Mutex<Map<String, i64>>,
    skill_repo: Arc<dyn aionui_db::ISkillRepository>,
    gate: tokio::sync::Mutex<Map<String, (usize, i64)>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    expected_revision: u64,
    action: Action,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Undo {
    expected_revision: u64,
    #[serde(default)]
    force: bool,
}
enum Request {
    Overview,
    Preview(Change),
    Apply(Change),
    Rollback(Undo),
    Refresh,
    Cold(cold::Cold),
    Startup,
    Flush,
}
impl SkillGovernanceService {
    fn config(&self) -> Result<Config> {
        Config::read(self.root.parent().context("no user data root")?)
    }
    pub(super) async fn start(s: &crate::AppServices, assistants: Arc<AssistantService>) -> Arc<Self> {
        let service = Arc::new(Self {
            pool: s.database.pool().clone(),
            root: s.data_dir.join("skill-governance"),
            builtin: s.skill_paths.builtin_skills_dir.clone(),
            local: s.identity_mode.is_local(),
            assistants,
            usage: s.skill_usage.clone(),
            deferred_exports: Default::default(),
            skill_repo: s.skill_repo.clone(),
            gate: Default::default(),
        });
        let weak = Arc::downgrade(&service);
        // Even with no exchange configured, existing user catalogs need startup repair.
        let has_catalog = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM skills WHERE source='user' AND enabled=1 AND deleted_at IS NULL)",
        )
        .fetch_one(&service.pool)
        .await
        .unwrap_or(false);
        tokio::spawn(async move {
            if let Some(s) = weak.upgrade()
                && (has_catalog || s.root.join("users").exists() || s.config().is_ok_and(|c| c.exchange_dir.is_some()))
            {
                let users = if s.local {
                    vec!["system_default_user".to_owned()]
                } else {
                    sqlx::query_scalar("SELECT id FROM users")
                        .fetch_all(&s.pool)
                        .await
                        .unwrap_or_default()
                };
                for u in users {
                    if let Err(e) = s.run(&u, Request::Startup).await {
                        tracing::warn!(%e,"skill governance startup failed")
                    }
                }
            }
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(s) = weak.upgrade() else { break };
                s.flush_all(false).await;
            }
        });
        service
    }
    async fn run(&self, user: &str, request: Request) -> Result<Value> {
        let mut sync = self.gate.lock().await;
        let dir = self.root.join("users").join(user_dir_name(user)?);
        let config = self.config()?;
        let writing = match &request {
            Request::Preview(_) | Request::Overview => false,
            Request::Cold(r) => !r.dry_run,
            Request::Refresh | Request::Startup => config.exchange_dir.is_some(),
            _ => true,
        };
        let _lock = if writing || dir.join(".governance.lock").exists() || dir.join(".pending-apply.json").exists() {
            Some(lock(&dir.join(".governance.lock"))?)
        } else {
            None
        };
        let refreshing = matches!(request, Request::Startup | Request::Refresh);
        if refreshing {
            let count = refresh_user_skill_descriptions(self.skill_repo.as_ref(), user).await?;
            sync.insert(user.to_owned(), (count, now_ms()));
        }
        let c = self.catalog(user).await?;
        self.recover(&dir, &c)?;
        let state: Settings = load(&dir.join("state.json"))?.unwrap_or_default();
        let flushed = self.flush(user, &dir)?;
        let days = usage::window(&dir)?;
        let audit = Audit {
            dir: &dir,
            c: &c,
            state: &state,
            days: &days,
        };
        let backup: Option<Backup> = load(&dir.join("backups/last-apply.json"))?;
        if !refreshing && (flushed || matches!(request, Request::Flush)) {
            let scheduled = match audit.export(self, matches!(request, Request::Flush)) {
                Ok(next) => next,
                Err(e) => {
                    tracing::warn!(%e,"skill usage export failed");
                    Some(now_ms() + 60_000)
                }
            };
            let mut queue = self.deferred_exports.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(deadline) = scheduled {
                queue.insert(user.into(), deadline);
            } else {
                queue.remove(user);
            }
        }
        let applying = matches!(request, Request::Apply(_));
        let response = match request {
            Request::Flush => return Ok(Value::Null),
            Request::Startup => {
                audit.export(self, true)?;
                if let Err(e) = audit.refresh(self) {
                    tracing::warn!(%e,"skill audit rejected")
                }
                return Ok(Value::Null);
            }
            Request::Overview => return self.overview(&audit, backup.as_ref(), &config, sync.get(user).copied()),
            Request::Refresh => {
                audit.export(self, true)?;
                let status = audit.refresh(self)?;
                return Ok(
                    json!({"status":status,"catalogRefreshedCount":sync[user].0,"auditSnapshot":audit.snapshot()?}),
                );
            }
            Request::Cold(r) => {
                state.check(r.expected_revision)?;
                let result = self.cold(user, &dir, &state, &c, &r, config.hub.as_ref()).await?;
                if r.dry_run {
                    return Ok(result);
                }
                result
            }
            Request::Preview(ch) | Request::Apply(ch) => {
                state.check(ch.expected_revision)?;
                let plan = state.plan(&c, ch.action, &audit.snapshot()?)?;
                if !applying {
                    return Ok(plan.preview);
                }
                if plan.next.revision == state.revision {
                    return Ok(
                        json!({"revision":state.revision,"operationId":uuid(),"backupId":null,"updatedAssistantIds":[],"skippedSuggestions":plan.preview["skippedSuggestions"],"warnings":[]}),
                    );
                }
                let b = Backup {
                    backup_id: uuid(),
                    created_at: now_ms(),
                    before: state.clone(),
                    after: plan.next,
                    changes: plan.changes,
                    rollback: false,
                };
                self.commit(user, &dir, &b).await?;
                json!({"revision":b.after.revision,"operationId":uuid(),"backupId":b.backup_id,"updatedAssistantIds":b.changes.keys().collect::<Vec<_>>(),"skippedSuggestions":plan.preview["skippedSuggestions"],"warnings":[]})
            }
            Request::Rollback(u) => {
                state.check(u.expected_revision)?;
                let b = backup
                    .filter(|b| !b.rollback && b.after.revision == state.revision)
                    .ok_or_else(|| conflict("SKILL_GOVERNANCE_NO_BACKUP", Value::Null))?;
                let mut conflicts = vec![];
                let mut skipped = vec![];
                let mut changes = Map::new();
                for (id, ch) in b.changes {
                    let Some(current) = c.people.get(&id) else {
                        skipped.push(id);
                        continue;
                    };
                    if current.set != ch.after {
                        conflicts.push(id.clone());
                    }
                    changes.insert(
                        id,
                        SkillChange {
                            before: current.set.clone(),
                            after: ch.before,
                        },
                    );
                }
                if !conflicts.is_empty() && !u.force {
                    return Err(conflict(
                        "SKILL_GOVERNANCE_UNDO_CONFLICT",
                        json!({"conflicts":conflicts}),
                    ));
                }
                let mut next = b.before;
                next.revision = state.revision + 1;
                let undo = Backup {
                    backup_id: b.backup_id,
                    created_at: now_ms(),
                    before: state.clone(),
                    after: next,
                    changes,
                    rollback: true,
                };
                self.commit(user, &dir, &undo).await?;
                json!({"revision":undo.after.revision,"restoredAssistantIds":undo.changes.keys().collect::<Vec<_>>(),"skippedDeletedAssistants":skipped,"conflicts":conflicts})
            }
        };
        if config.exchange_dir.is_some() {
            let export = async {
                let c = self.catalog(user).await?;
                let state = load(&dir.join("state.json"))?.context("missing state")?;
                Audit {
                    dir: &dir,
                    c: &c,
                    state: &state,
                    days: &days,
                }
                .export(self, true)
            }
            .await;
            if let Err(e) = export {
                tracing::warn!(%e,"governance export failed after commit")
            }
        }
        Ok(response)
    }
    fn overview(
        &self,
        a: &Audit<'_>,
        backup: Option<&Backup>,
        config: &Config,
        sync: Option<(usize, i64)>,
    ) -> Result<Value> {
        let c = a.c;
        let state = a.state;
        let snapshot = a.snapshot()?;
        let ledger = load::<Install>(&self.root.join("install.json"))?.map(|i| i.ledger_started_at);
        let stale = c
            .skills
            .values()
            .filter(|s| {
                s.row.source == "user"
                    && catalog_manifest(Path::new(&s.row.path))
                        .and_then(|text| parse_frontmatter_fields(&text))
                        .is_some_and(|(_, d)| s.row.description.as_ref() != Some(&d))
            })
            .count();
        let complete = audit::has_coverage(&snapshot);
        let assistants: Vec<_> = c
            .people
            .iter()
            .map(|(id, p)| {
                let t = state.template(id, c).unwrap_or_else(|| p.effective.clone());
                json!({
                    "assistantId": id, "name": p.name, "source": p.source, "enabled": p.enabled,
                    "role": state.assistant_roles.get(id), "skillsMode": p.set.mode,
                    "effectiveSkills": p.effective, "templateDiff": {
                        "added": p.effective.difference(&t).collect::<Vec<_>>(),
                        "removed": t.difference(&p.effective).collect::<Vec<_>>()
                    }
                })
            })
            .collect();
        let skills: Vec<_> = c
            .skills
            .iter()
            .map(|(n, s)| {
                let ids = c.attached(n);
                let disabled = ids.iter().filter(|id| !c.people[**id].enabled).count();
                let blockers = cold::blockers(self.local, config.hub.as_ref(), state, c, n, true);
                json!({
                    "name": n, "description": s.row.description.as_deref().unwrap_or_default(),
                    "source": if s.row.source=="user"{"custom"}else{&s.row.source},
                    "isBuiltin": s.row.source=="builtin", "isAutoInject": c.auto.contains(n),
                    "tier": state.tier(n), "tierSource": if state.skill_tiers.contains_key(n){"manual"}else{"default"},
                    "promptCost": s.cost, "usage30d": a.usage(n,&snapshot,complete), "usedByAssistantIds": ids,
                    "usedByDisabledAssistantCount": disabled, "canArchiveToExtra": blockers.is_empty(),
                    "archiveBlockers": blockers
                })
            })
            .collect();
        let last = backup.filter(|b| !b.rollback).map(|b| {
            json!({
                "backupId":b.backup_id, "createdAt":b.created_at, "summary":format!("{} assistants",b.changes.len()),
                "canRollback":state.revision==b.after.revision
            })
        });
        Ok(json!({
            "revision":state.revision, "settings":{"observationDays":state.observation_days},
            "indexFixedChars":aionui_extension::skill_budget::fixed_chars(),
            "skills":skills, "assistants":assistants, "roleTemplates":state.role_templates,
            "auditSnapshot":snapshot, "lastBackup":last,
            "ledgerStartedAt":ledger,"hiddenSkills":c.hidden.values().collect::<Vec<_>>(),
            "catalogSync":{"refreshedCount":sync.map_or(0,|s|s.0),"lastRefreshedAt":sync.map(|s|s.1),
                "hiddenCount":c.hidden.len(),"staleCount":stale},
            "dormantExtras":state.dormant_extras.iter().map(|(name, item)| json!({
                "skillName":name, "description":item["description"].as_str().unwrap_or_default(),
                "archivedAt":item["archivedAt"], "extraPath":item["extraPath"]
            })).collect::<Vec<_>>()
        }))
    }
}
