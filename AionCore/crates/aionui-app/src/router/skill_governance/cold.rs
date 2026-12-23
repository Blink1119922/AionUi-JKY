//! Single-skill physical move. Never recurse through a client link.
use super::*;
use std::io::ErrorKind;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Cold {
    pub expected_revision: u64,
    action: String,
    skill_name: String,
    #[serde(default)]
    pub dry_run: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Hub {
    #[serde(alias = "skillsDir")]
    primary_dir: PathBuf,
    #[serde(alias = "extraSkillsDir")]
    extra_dir: PathBuf,
    #[serde(alias = "cliSkillTargets")]
    cli_targets: [PathBuf; 4],
    dormant_manifest_path: PathBuf,
}
impl Hub {
    #[cfg(windows)]
    pub fn desktop() -> Self {
        Self {
            primary_dir: "J:/ExampleWorkspace/L/.agents/skills".into(),
            extra_dir: "J:/ExampleWorkspace/L/.agents/extra-skills".into(),
            dormant_manifest_path: "J:/ExampleWorkspace/L/.agents/tmp/skill-governance-keep/dormant-unmounted.json".into(),
            cli_targets: [
                "J:/ExampleCodex/profile/.codex/skills",
                "J:/ExampleWorkspace/Profiles/Claude/skills",
                "J:/ExampleWorkspace/Profiles/Antigravity/config/profile/.gemini/config/skills",
                "J:/ExampleWorkspace/Profiles/Antigravity/config/profile/.gemini/antigravity-cli/skills",
            ]
            .map(PathBuf::from),
        }
    }
}
pub(super) fn reparse(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.is_symlink()
    }
}
fn absent(p: &Path) -> bool {
    fs::symlink_metadata(p).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}
fn safe_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('.')
        && !n.ends_with('.')
        && n.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}
fn same(p: &Path, q: &Path) -> bool {
    p.to_string_lossy()
        .replace('/', "\\")
        .eq_ignore_ascii_case(&q.to_string_lossy().replace('/', "\\"))
}
fn safe_root(path: &Path) -> bool {
    path.is_absolute()
        && path.ancestors().all(|p| {
            !p.to_string_lossy()
                .to_ascii_lowercase()
                .replace('\\', "/")
                .contains("/roaming/aionui")
                && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !reparse(&m))
        })
}
#[cfg(windows)]
fn linked(p: &Path, src: &Path) -> bool {
    junction::exists(p).unwrap_or(false) && junction::get_target(p).is_ok_and(|q| same(dunce::simplified(&q), src))
}
#[cfg(not(windows))]
fn linked(_: &Path, _: &Path) -> bool {
    false
}
fn create_link(p: &Path, src: &Path) -> Result<()> {
    anyhow::ensure!(absent(p), "client link collision");
    #[cfg(windows)]
    junction::create(src, p)?;
    anyhow::ensure!(linked(p, src), "junction readback failed");
    Ok(())
}
fn remove_link(p: &Path, src: &Path) -> Result<()> {
    // The source has already moved. junction::get_target follows exists()
    // and rejects dangling links. read_link opens the reparse point itself.
    anyhow::ensure!(
        fs::read_link(p).is_ok_and(|q| same(dunce::simplified(&q), src)),
        "unexpected client link"
    );
    fs::remove_dir(p)?;
    Ok(())
}

pub(super) fn blockers(
    local: bool,
    hub: Option<&Hub>,
    state: &Settings,
    c: &Catalog,
    n: &str,
    archive: bool,
) -> Vec<&'static str> {
    let mut out = vec![];
    if !local || !cfg!(windows) {
        out.push("LOCAL_ONLY")
    }
    if !safe_name(n) {
        out.push("INVALID_NAME");
        return out;
    }
    if protected(n) || state.tier(n) == "core" {
        out.push("CORE")
    }
    if archive {
        if state.tier(n) != "dormant" {
            out.push("NOT_DORMANT")
        }
        if !c.attached(n).is_empty() {
            out.push("STILL_ATTACHED")
        }
        if state.role_templates.values().any(|t| t.skills.contains(n)) {
            out.push("IN_TEMPLATE")
        }
        if c.skills.get(n).is_none_or(|s| s.row.source != "user") {
            out.push("NOT_CUSTOM")
        }
    } else if !state.dormant_extras.contains_key(n) || c.skills.get(n).is_some_and(|s| s.row.source == "user") {
        out.push("NOT_ARCHIVED")
    }
    let Some(h) = hub else {
        out.push("ISOLATED_DISABLED");
        return out;
    };
    if !out.is_empty() {
        return out;
    }
    let roots = [
        &h.primary_dir,
        &h.extra_dir,
        &h.cli_targets[0],
        &h.cli_targets[1],
        &h.cli_targets[2],
        &h.cli_targets[3],
    ];
    if roots
        .iter()
        .enumerate()
        .any(|(i, p)| !safe_root(p) || roots[..i].iter().any(|q| same(p, q)))
    {
        out.push("UNSAFE_ROOT");
        return out;
    }
    let primary = h.primary_dir.join(n);
    let extra = h.extra_dir.join(n);
    let (src, dest) = if archive {
        (&primary, &extra)
    } else {
        (&extra, &primary)
    };
    if !absent(dest) {
        out.push("DESTINATION_EXISTS")
    }
    if !safe_root(src) || !fs::symlink_metadata(src.join("SKILL.md")).is_ok_and(|m| m.is_file() && !reparse(&m)) {
        out.push("UNSAFE_SOURCE")
    }
    if archive
        && !dunce::canonicalize(&c.skills[n].row.path)
            .is_ok_and(|p| dunce::canonicalize(src).is_ok_and(|q| same(&p, &q)))
    {
        out.push("NOT_SHARED")
    }
    for root in &h.cli_targets {
        let p = root.join(n);
        if !absent(&p) && (!archive || !linked(&p, &primary)) {
            out.push("CLIENT_CONFLICT");
            break;
        }
    }
    out
}

struct Move<'a> {
    hub: &'a Hub,
    primary: PathBuf,
    extra: PathBuf,
    archive: bool,
    original: Option<Value>,
    manifest_changed: bool,
    moved: bool,
    changed: Vec<PathBuf>,
    state_written: bool,
}
impl Move<'_> {
    fn execute(&mut self, n: &str, user_dir: &str) -> Result<()> {
        let mut manifest = self
            .original
            .clone()
            .unwrap_or_else(|| json!({"schemaVersion":1,"skills":{}}));
        anyhow::ensure!(
            manifest["schemaVersion"] == 1 && manifest["skills"].is_object(),
            "invalid dormant manifest"
        );
        let items = manifest["skills"].as_object_mut().unwrap();
        anyhow::ensure!(
            items
                .iter()
                .all(|(k, v)| safe_name(k) && v["archivedBy"].is_string() && v["archivedAt"].is_string()),
            "corrupt dormant manifest"
        );
        if self.archive {
            anyhow::ensure!(!items.keys().any(|k| k.eq_ignore_ascii_case(n)), "already archived");
            items.insert(
                n.into(),
                json!({"archivedAt":usage::now().to_rfc3339(),"archivedBy":user_dir}),
            );
        } else {
            anyhow::ensure!(
                items.get(n).is_some_and(|v| v["archivedBy"] == user_dir),
                "archive owner mismatch"
            );
            items.remove(n);
        }
        manifest["updatedAt"] = json!(usage::now().to_rfc3339());
        let mut verified = Vec::new();
        if self.archive {
            for root in &self.hub.cli_targets {
                let p = root.join(n);
                if !absent(&p) {
                    anyhow::ensure!(linked(&p, &self.primary), "not a matching junction");
                    verified.push(p);
                }
            }
            save(&self.hub.dormant_manifest_path, &manifest)?;
            self.manifest_changed = true;
            fs::rename(&self.primary, &self.extra)?;
        } else {
            fs::rename(&self.extra, &self.primary)?
        }
        self.moved = true;
        for root in &self.hub.cli_targets {
            let p = root.join(n);
            if self.archive {
                if !verified.contains(&p) {
                    continue;
                }
                remove_link(&p, &self.primary)?;
            } else {
                create_link(&p, &self.primary)?
            }
            self.changed.push(p);
        }
        if !self.archive {
            save(&self.hub.dormant_manifest_path, &manifest)?;
            self.manifest_changed = true;
        }
        for root in &self.hub.cli_targets {
            let p = root.join(n);
            anyhow::ensure!(
                if self.archive {
                    absent(&p)
                } else {
                    linked(&p, &self.primary)
                },
                "client links changed during migration"
            )
        }
        Ok(())
    }
    fn undo(&self, dir: &Path, state: &Settings) -> Result<()> {
        if self.state_written {
            save(&dir.join("state.json"), state)?;
        }
        if !self.archive {
            for p in self.changed.iter().rev() {
                remove_link(p, &self.primary)?;
            }
        }
        if self.moved {
            if self.archive {
                fs::rename(&self.extra, &self.primary)?
            } else {
                fs::rename(&self.primary, &self.extra)?
            }
        }
        if self.archive {
            for p in self.changed.iter().rev() {
                create_link(p, &self.primary)?;
            }
        }
        if self.manifest_changed {
            if let Some(v) = &self.original {
                save(&self.hub.dormant_manifest_path, v)?
            } else {
                fs::remove_file(&self.hub.dormant_manifest_path)?;
            }
        }
        Ok(())
    }
}

impl SkillGovernanceService {
    pub(super) async fn cold(
        &self,
        user: &str,
        dir: &Path,
        state: &Settings,
        c: &Catalog,
        r: &Cold,
        hub: Option<&Hub>,
    ) -> Result<Value> {
        if !self.local || user != "system_default_user" {
            return Err(Failure::LocalOnly.into());
        }
        let n = r.skill_name.as_str();
        let archive = match r.action.as_str() {
            "archive" => true,
            "restore" => false,
            _ => return Err(bad("Unknown cold action")),
        };
        let reasons = blockers(self.local, hub, state, c, n, archive);
        let cli = hub
            .map(|h| {
                h.cli_targets
                    .iter()
                    .zip(["codex", "claude", "antigravity", "antigravity-cli"])
                    .map(|(p, name)| {
                        json!({
                            "name":name, "targetPath":p.join(n), "action":if archive{"unlink"}else{"link"},
                            "status":if !reasons.is_empty(){"blocked"}else if r.dry_run{"planned"}else{"done"}
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut response = json!({"dryRun":r.dry_run,"revision":state.revision,"skillName":n,"location":if archive{"extra"}else{"primary"},"blockers":reasons,"cliTargets":cli});
        if r.dry_run {
            return Ok(response);
        }
        if !reasons.is_empty() {
            return Err(conflict("SKILL_GOVERNANCE_ARCHIVE_BLOCKED", response));
        }
        let h = hub.context("no hub")?;
        let parent = h.dormant_manifest_path.parent().context("manifest path")?;
        anyhow::ensure!(
            parent.is_absolute() && parent.ancestors().filter(|p| !absent(p)).all(safe_root),
            "unsafe manifest parent"
        );
        let _lock = lock(&parent.join(".cold.lock"))?;
        let keep = parent.join("keep.md");
        if absent(&keep) {
            fs::write(
                keep,
                "Skill governance dormant manifest. Retain while skills are archived.\n",
            )?
        }
        anyhow::ensure!(
            absent(&h.dormant_manifest_path)
                || fs::symlink_metadata(&h.dormant_manifest_path).is_ok_and(|m| m.is_file() && !reparse(&m)),
            "unsafe manifest"
        );
        let mut movement = Move {
            hub: h,
            primary: h.primary_dir.join(n),
            extra: h.extra_dir.join(n),
            archive,
            original: load(&h.dormant_manifest_path)?,
            manifest_changed: false,
            moved: false,
            changed: vec![],
            state_written: false,
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // A normal assistant edit can race preflight without taking .governance.lock.
        // Recheck effective references while holding SQLite's writer reservation.
        if archive {
            let attached: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                   SELECT 1 FROM assistant_definitions d
                   WHERE d.deleted_at IS NULL AND (d.user_id=? OR (d.user_id IS NULL AND NOT EXISTS (
                       SELECT 1 FROM assistant_definitions u WHERE u.user_id=? AND
                       (u.assistant_id=d.assistant_id OR (u.source=d.source AND u.source_ref=d.source_ref))
                   ))) AND (d.default_skills_mode='auto' OR EXISTS (
                       SELECT 1 FROM json_each(d.default_skill_ids) WHERE value=?
                   ))
                 )",
            )
            .bind(user)
            .bind(user)
            .bind(n)
            .fetch_one(&mut *tx)
            .await?;
            if attached {
                return Err(conflict(
                    "SKILL_GOVERNANCE_ARCHIVE_BLOCKED",
                    json!({"blockers":["STILL_ATTACHED"]}),
                ));
            }
        }
        let mut next = state.clone();
        next.revision += 1;
        let stamp = now_ms();
        let id = if archive {
            let row = &c.skills[n].row;
            next.dormant_extras.insert(n.into(),json!({"skillName":n,"description":row.description,"archivedAt":stamp,"extraPath":movement.extra,"rowId":row.id}));
            row.id.clone()
        } else {
            let old = next.dormant_extras.remove(n).context("archive missing")?;
            anyhow::ensure!(old["extraPath"] == json!(movement.extra), "hub changed");
            old["rowId"].as_str().context("archive missing id")?.to_owned()
        };
        let result = async {
            movement.execute(n, &user_dir_name(user)?)?;
            let sql = if archive {
                "UPDATE skills SET enabled=0,deleted_at=?,updated_at=?
                 WHERE user_id=? AND name=? AND id=? AND deleted_at IS NULL AND enabled=1 AND source='user'"
            } else {
                "UPDATE skills SET enabled=1,deleted_at=?,updated_at=?
                 WHERE user_id=? AND name=? AND id=? AND deleted_at IS NOT NULL AND source='user'"
            };
            let res = sqlx::query(sql)
                .bind(archive.then_some(stamp))
                .bind(stamp)
                .bind(user)
                .bind(n)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            anyhow::ensure!(res.rows_affected() == 1, "skill changed");
            save(&dir.join("state.json"), &next)?;
            movement.state_written = true;
            tx.commit().await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(e) = result {
            movement.undo(dir, state).context("cold rollback incomplete")?;
            return Err(e);
        }
        response["revision"] = json!(next.revision);
        Ok(response)
    }
}
