use super::*;
use aionui_extension::skill_budget::{fixed_chars, index_line_chars, truncate_description};

pub(super) struct Person {
    pub name: String,
    pub source: String,
    pub system: bool,
    pub enabled: bool,
    pub set: SkillSet,
    pub effective: Names,
}
pub(super) struct Skill {
    pub row: aionui_db::SkillRow,
    pub cost: Value,
    pub chars: i64,
}
pub(super) struct Catalog {
    pub people: Map<String, Person>,
    pub skills: Map<String, Skill>,
    pub hidden: Map<String, Value>,
    pub auto: Names,
    pub selectable: Names,
}
impl Catalog {
    pub fn attached(&self, n: &str) -> Vec<&String> {
        self.people
            .iter()
            .filter_map(|(id, p)| p.effective.contains(n).then_some(id))
            .collect()
    }
    fn cost(&self, list: &Names) -> i64 {
        let lines: Vec<_> = list.iter().filter_map(|n| self.skills.get(n)).collect();
        if lines.is_empty() {
            0
        } else {
            fixed_chars() as i64 + lines.iter().map(|s| s.chars).sum::<i64>()
        }
    }
    fn fixed(&self, names: &Names) -> SkillSet {
        SkillSet {
            mode: "fixed".into(),
            ids: names.difference(&self.auto).cloned().collect(),
            disabled: self.auto.difference(names).cloned().collect(),
        }
    }
}
impl SkillGovernanceService {
    pub(super) async fn catalog(&self, user: &str) -> Result<Catalog> {
        let mut c = Catalog {
            people: Map::new(),
            skills: Map::new(),
            hidden: Map::new(),
            auto: Names::new(),
            selectable: Names::new(),
        };
        let rows = sqlx::query_as::<_, aionui_db::SkillRow>(
            "SELECT * FROM skills WHERE (user_id=? OR user_id IS NULL)
             ORDER BY user_id IS NULL DESC, name, updated_at, id",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let name = row.name.clone();
            if !row.enabled || row.deleted_at.is_some() {
                c.hidden.insert(
                    name.clone(),
                    json!({"name": name, "source":row.source,
                    "reason":if row.deleted_at.is_some() {"deleted"} else {"disabled"},
                    "isBuiltin":row.source=="builtin"}),
                );
                continue;
            }
            let description = row.description.as_deref().unwrap_or_default();
            let raw = description.chars().count();
            let chars = index_line_chars(&name, description) as i64;
            let injected = truncate_description(description);
            let cost = json!({"rawDescriptionChars":raw,"injectedDescriptionChars":injected.chars().count(),"truncated":injected!=description,"indexLineChars":chars});
            c.skills.insert(name, Skill { row, cost, chars });
        }
        c.hidden.retain(|name, _| !c.skills.contains_key(name));
        for (n, s) in &c.skills {
            if s.row.source == "builtin" && Path::new(&s.row.path).starts_with(self.builtin.join("auto-inject")) {
                c.auto.insert(n.clone());
            } else {
                c.selectable.insert(n.clone());
            }
        }
        for (row, enabled) in self.assistants.skill_governance_catalog(user).await? {
            let set = SkillSet::try_from(&row)?;
            let effective = resolve_effective_skill_set(&set, &c.selectable, &c.auto);
            c.people.insert(
                row.assistant_id,
                Person {
                    name: row.name,
                    source: row.source,
                    system: row.owner_type == "system",
                    enabled,
                    set,
                    effective,
                },
            );
        }
        Ok(c)
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(super) enum Action {
    SetConfig {
        #[serde(default)]
        skill_tiers: Map<String, String>,
        #[serde(default)]
        assistant_roles: Map<String, Option<String>>,
        observation_days: Option<u32>,
    },
    SyncRole {
        role: String,
        skills: Names,
        disabled_auto_inject_skills: Names,
        #[serde(default = "preserve")]
        sync_mode: String,
    },
    UpdateAssistants {
        operations: Vec<Operation>,
    },
    ApplySuggestions {
        suggestion_ids: Names,
    },
}
fn preserve() -> String {
    "preserve_overrides".into()
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Operation {
    assistant_id: String,
    mode: String,
    #[serde(default)]
    add_skills: Names,
    #[serde(default)]
    remove_skills: Names,
    skills: Option<Names>,
    disabled_auto_inject_skills: Option<Names>,
}
pub(super) struct Plan {
    pub next: Settings,
    pub changes: Map<String, SkillChange>,
    pub preview: Value,
}
fn validate(cond: bool) -> Result<()> {
    if !cond {
        return Err(bad("Invalid skill governance operation"));
    }
    Ok(())
}
impl Settings {
    pub fn template(&self, id: &str, c: &Catalog) -> Option<Names> {
        self.assistant_roles
            .get(id)
            .and_then(|r| self.role_templates.get(r))
            .map(|t| t.effective(c))
    }
    pub fn plan(&self, c: &Catalog, action: Action, audit: &Value) -> Result<Plan> {
        let mut next = self.clone();
        let mut targets = Map::new();
        let mut skipped = Vec::new();
        let mut preserved = Map::new();
        let suggestions = matches!(action, Action::ApplySuggestions { .. });
        match action {
            Action::SetConfig {
                skill_tiers,
                assistant_roles,
                observation_days,
            } => {
                if let Some(days) = observation_days {
                    validate((14..=30).contains(&days))?;
                    next.observation_days = days;
                }
                for (n, t) in skill_tiers {
                    validate(
                        c.skills.contains_key(&n)
                            && matches!(t.as_str(), "core" | "role" | "dormant")
                            && (!protected(&n) || t == "core"),
                    )?;
                    next.skill_tiers.insert(n, t);
                }
                for (id, r) in assistant_roles {
                    validate(c.people.contains_key(&id))?;
                    if let Some(role) = r {
                        validate(ROLES.contains(&role.as_str()))?;
                        next.assistant_roles.insert(id, role);
                    } else {
                        next.assistant_roles.remove(&id);
                    }
                }
            }
            Action::SyncRole {
                role,
                skills,
                disabled_auto_inject_skills,
                sync_mode,
            } => {
                validate(
                    ROLES.contains(&role.as_str())
                        && skills.is_subset(&c.selectable)
                        && disabled_auto_inject_skills.is_subset(&c.auto)
                        && matches!(sync_mode.as_str(), "preserve_overrides" | "reset_to_template"),
                )?;
                let template = Template {
                    skills,
                    disabled_auto_inject_skills,
                };
                let old = self
                    .role_templates
                    .get(&role)
                    .context("missing role template")?
                    .effective(c);
                let new = template.effective(c);
                for (id, p) in &c.people {
                    if self.assistant_roles.get(id) != Some(&role) {
                        continue;
                    }
                    let mut target = new.clone();
                    if sync_mode == "preserve_overrides" {
                        let overrides: Names = p.effective.symmetric_difference(&old).cloned().collect();
                        target.extend(p.effective.difference(&old).cloned());
                        target.retain(|n| !old.contains(n) || p.effective.contains(n));
                        preserved.insert(id.clone(), overrides);
                    }
                    targets.insert(id.clone(), target);
                }
                next.role_templates.insert(role, template);
            }
            Action::UpdateAssistants { operations } => {
                validate(!operations.is_empty())?;
                for op in operations {
                    let id = op.assistant_id;
                    let p = c.people.get(&id).ok_or_else(|| bad("Unknown assistant"))?;
                    validate(!targets.contains_key(&id))?;
                    let mut target = match op.mode.as_str() {
                        "align_role" => self.template(&id, c).ok_or_else(|| bad("Missing role"))?,
                        "set" => {
                            let names = op.skills.ok_or_else(|| bad("Missing skills"))?;
                            validate(names.is_subset(&c.selectable))?;
                            names.union(&c.auto).cloned().collect()
                        }
                        "delta" => {
                            validate(
                                op.add_skills.is_disjoint(&op.remove_skills)
                                    && op.add_skills.iter().all(|n| c.skills.contains_key(n)),
                            )?;
                            p.effective
                                .union(&op.add_skills)
                                .filter(|n| !op.remove_skills.contains(*n))
                                .cloned()
                                .collect()
                        }
                        _ => return Err(bad("Unknown operation")),
                    };
                    if let Some(d) = op.disabled_auto_inject_skills {
                        validate(d.is_subset(&c.auto))?;
                        target.extend(c.auto.iter().cloned());
                        target.retain(|n| !d.contains(n));
                    }
                    targets.insert(id, target);
                }
            }
            Action::ApplySuggestions { suggestion_ids } => {
                for id in suggestion_ids {
                    let Some(s) = audit["suggestions"]
                        .as_array()
                        .and_then(|v| v.iter().find(|s| s["id"] == id))
                    else {
                        skipped.push(id);
                        continue;
                    };
                    let n = s["skillName"].as_str().context("invalid snapshot")?;
                    next.skill_tiers.insert(n.into(), "dormant".into());
                    for t in next.role_templates.values_mut() {
                        t.skills.remove(n);
                    }
                    for (aid, p) in &c.people {
                        if p.effective.contains(n) {
                            targets
                                .entry(aid.clone())
                                .or_insert_with(|| p.effective.clone())
                                .remove(n);
                        }
                    }
                }
            }
        }
        let mut changes = Map::new();
        let mut affected = vec![];
        let mut total = 0i64;
        for (id, target) in targets {
            let p = &c.people[&id];
            let after = c.fixed(&target);
            if after == p.set {
                continue;
            }
            let delta = c.cost(&target) - c.cost(&p.effective);
            total += delta;
            affected.push(json!({
                "assistantId":id,"name":p.name,"isBuiltin":p.source=="builtin","willCreateClone":p.system,
                "modeChange":(p.set.mode=="auto").then_some("auto→fixed"),
                "beforeCount":p.effective.len(),"afterCount":target.len(),
                "added":target.difference(&p.effective).collect::<Vec<_>>(),
                "removed":p.effective.difference(&target).collect::<Vec<_>>(),
                "preservedOverrides":preserved.remove(&id).unwrap_or_default(),"charDelta":delta
            }));
            changes.insert(
                id,
                SkillChange {
                    before: p.set.clone(),
                    after,
                },
            );
        }
        let digest = audit::hash(&json!([next, changes]))?;
        let preview = json!({"revision":self.revision,"planDigest":digest,"affectedAssistants":affected,"skippedSuggestions":skipped,"warnings":[],"totalCharDelta":total});
        // Explicit config saves still create a revision and export even when saving defaults.
        if !suggestions || !changes.is_empty() || next != *self {
            next.revision += 1;
        }
        Ok(Plan { next, changes, preview })
    }
}
