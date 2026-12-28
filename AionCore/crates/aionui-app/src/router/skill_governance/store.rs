use super::*;
use serde::de::DeserializeOwned;
use std::{fs::File, io::Write};

pub(super) fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn save(path: &Path, v: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, v)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    for n in 0..=5 {
        match temp.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) if n < 5 && cfg!(windows) => {
                temp = e.file;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.error.into()),
        }
    }
    unreachable!()
}
pub(super) fn lock(path: &Path) -> Result<File> {
    fs::create_dir_all(path.parent().context("missing parent")?)?;
    let f = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    f.try_lock()
        .map_err(|_| conflict("SKILL_GOVERNANCE_BUSY", Value::Null))?;
    Ok(f)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Config {
    pub exchange_dir: Option<PathBuf>,
    pub hub: Option<cold::Hub>,
}
#[cfg(windows)]
fn same_desktop_path(left: &Path, right: &Path) -> bool {
    let normalize = |p: &Path| dunce::simplified(p).to_string_lossy().replace('/', "\\");
    normalize(left)
        .trim_end_matches('\\')
        .eq_ignore_ascii_case(normalize(right).trim_end_matches('\\'))
}

#[cfg(windows)]
#[test]
fn desktop_path_accepts_verbatim_prefix_and_trailing_slashes() {
    let desktop = Path::new(r"C:\ExampleWorkspace\AionUi");
    assert!(same_desktop_path(desktop, Path::new(r"\\?\C:\ExampleWorkspace\aionui\")));
    assert!(same_desktop_path(desktop, Path::new("C:/ExampleWorkspace/AionUi/")));
    assert!(!same_desktop_path(desktop, Path::new(r"C:\ExampleWorkspace\AionUi-test")));
}

impl Config {
    pub fn read(data: &Path) -> Result<Self> {
        if let Some(config) = load(&data.join("skill-governance/config.json"))? {
            return Ok(config);
        }
        // Only the embedded desktop's default data root opts in implicitly.
        #[cfg(windows)]
        if let Some(base) = dirs::data_dir() {
            let root = base.join("AionUi");
            if [root.clone(), root.join("aionui")]
                .iter()
                .any(|p| same_desktop_path(p, data))
            {
                return Ok(Self {
                    exchange_dir: Some("J:/ExampleWorkspace/L/ExampleProject/tmp/skill-governance".into()),
                    hub: Some(cold::Hub::desktop()),
                });
            }
        }
        Ok(Self::default())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Install {
    pub install_id: String,
    pub ledger_started_at: i64,
    #[serde(default)]
    pub relay_started_at: Option<i64>,
}

impl SkillGovernanceService {
    pub(super) fn install(&self) -> Result<Install> {
        let path = self.root.join("install.json");
        if let Some(i) = load::<Install>(&path)?
            && i.relay_started_at.is_some()
        {
            return Ok(i);
        }
        let _guard = lock(&self.root.join(".install.lock"))?;
        let mut i = load::<Install>(&path)?.unwrap_or_else(|| Install {
            install_id: uuid(),
            ledger_started_at: now_ms(),
            relay_started_at: None,
        });
        i.relay_started_at.get_or_insert_with(now_ms);
        save(&path, &i)?;
        Ok(i)
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct Template {
    pub skills: Names,
    pub disabled_auto_inject_skills: Names,
}
impl Template {
    pub fn effective(&self, c: &Catalog) -> Names {
        self.skills
            .union(&c.auto.difference(&self.disabled_auto_inject_skills).cloned().collect())
            .cloned()
            .collect()
    }
}
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Settings {
    pub revision: u64,
    pub observation_days: u32,
    pub skill_tiers: Map<String, String>,
    pub assistant_roles: Map<String, String>,
    pub role_templates: Map<String, Template>,
    pub dormant_extras: Map<String, Value>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            revision: 0,
            observation_days: 21,
            skill_tiers: Map::new(),
            assistant_roles: Map::new(),
            role_templates: ROLES.iter().map(|r| (r.to_string(), Template::default())).collect(),
            dormant_extras: Map::new(),
        }
    }
}
impl Settings {
    pub fn tier(&self, name: &str) -> &str {
        if protected(name) {
            "core"
        } else {
            self.skill_tiers.get(name).map_or("role", String::as_str)
        }
    }
    pub fn check(&self, revision: u64) -> Result<()> {
        if self.revision != revision {
            return Err(conflict(
                "SKILL_GOVERNANCE_REVISION_CONFLICT",
                json!({"revision":self.revision}),
            ));
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Backup {
    pub backup_id: String,
    pub created_at: i64,
    pub before: Settings,
    pub after: Settings,
    pub changes: Map<String, SkillChange>,
    pub rollback: bool,
}
impl Backup {
    pub fn finish(&self, dir: &Path) -> Result<()> {
        save(&dir.join("backups/last-apply.json"), self)?;
        save(&dir.join("state.json"), &self.after)?;
        fs::remove_file(dir.join(".pending-apply.json"))?;
        Ok(())
    }
}
impl SkillGovernanceService {
    pub(super) async fn commit(&self, user: &str, dir: &Path, b: &Backup) -> Result<()> {
        self.install()?;
        let path = dir.join(".pending-apply.json");
        save(&path, b)?;
        if let Err(e) = self.assistants.batch_apply_skill_sets_in_tx(user, &b.changes).await {
            fs::remove_file(path)?;
            return Err(match e {
                aionui_db::DbError::Conflict(_) => conflict("SKILL_GOVERNANCE_ASSISTANT_CONFLICT", Value::Null),
                _ => e.into(),
            });
        }
        b.finish(dir)
    }
    pub(super) fn recover(&self, dir: &Path, c: &Catalog) -> Result<()> {
        let path = dir.join(".pending-apply.json");
        let Some(b) = load::<Backup>(&path)? else { return Ok(()) };
        let matches = |after: bool| {
            b.changes.iter().all(|(id, ch)| {
                c.people
                    .get(id)
                    .is_some_and(|a| &a.set == if after { &ch.after } else { &ch.before })
            })
        };
        if matches(true) {
            b.finish(dir)
        } else if matches(false) {
            fs::remove_file(path)?;
            Ok(())
        } else {
            Err(conflict("SKILL_GOVERNANCE_RECOVERY_CONFLICT", Value::Null))
        }
    }
}
