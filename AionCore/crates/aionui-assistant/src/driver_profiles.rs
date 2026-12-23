//! User-scoped overrides, outside the default assistant Markdown search path.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use aionui_api_types::{DriverModelMode, DriverProfileDto, UpdateDriverProfileRequest};
use serde::{Deserialize, Serialize};

use crate::AssistantError;

pub(crate) const DRIVERS: [&str; 4] = ["codex", "antigravity", "claude", "aionrs"];

fn storage_error(error: impl std::fmt::Display) -> AssistantError {
    AssistantError::Internal(format!("Assistant driver profile storage: {error}"))
}

pub(crate) fn check_driver(driver: &str) -> Result<(), AssistantError> {
    if DRIVERS.contains(&driver) {
        Ok(())
    } else {
        Err(AssistantError::BadRequest(format!(
            "Unsupported assistant driver '{driver}'"
        )))
    }
}

// The directory is a standalone component on case-insensitive Windows volumes.
// Escape uppercase letters and reserved device names as well as separators.
fn assistant_dir_name(id: &str) -> Result<String, AssistantError> {
    if id.is_empty() {
        return Err(AssistantError::BadRequest("Empty assistant id".into()));
    }
    let device = matches!(id, "con" | "prn" | "aux" | "nul")
        || (id.len() == 4 && (id.starts_with("com") || id.starts_with("lpt")) && id.as_bytes()[3].is_ascii_digit());
    let mut name = String::new();
    for (index, byte) in id.bytes().enumerate() {
        if !(device && index == 0)
            && (byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_'))
        {
            name.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(name, "%{byte:02X}").expect("writing to a string");
        }
    }
    Ok(name)
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriverSettings {
    default_model_mode: DriverModelMode,
    default_model_value: Option<String>,
    updated_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileIndex {
    schema_version: u32,
    drivers: BTreeMap<String, DriverSettings>,
}

impl Default for ProfileIndex {
    fn default() -> Self {
        Self {
            schema_version: 1,
            drivers: BTreeMap::new(),
        }
    }
}

// Both files are public parts of the format. Persist the intended pair before
// changing either, so a retry after a failed rename or process exit finishes it.
#[derive(Serialize, Deserialize)]
struct PendingChange {
    index: ProfileIndex,
    driver: String,
    rule: Option<String>,
}

fn read_optional(path: &Path) -> Result<Option<String>, AssistantError> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(storage_error(e)),
    }
}

fn remove_file(path: &Path) -> Result<(), AssistantError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(storage_error(e)),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), AssistantError> {
    // The owner lock serializes writers, including recovery after an interruption.
    let tmp = path.with_added_extension("tmp");
    let result = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(storage_error)
}

pub(crate) struct DriverProfiles {
    dir: PathBuf,
    // Hold the same owner lock through assistant existence checks and deletion.
    owner_lock: Option<File>,
}

impl DriverProfiles {
    pub(crate) async fn open(root: &Path, user: &str, assistant: &str, write: bool) -> Result<Self, AssistantError> {
        let owner = aionui_common::user_dir_name(user).map_err(|e| AssistantError::BadRequest(e.to_string()))?;
        let parent = root.join("assistant-driver-profiles").join("users").join(owner);
        let dir = parent.join(assistant_dir_name(assistant)?);
        tokio::task::spawn_blocking(move || {
            // A first read of an unconfigured owner needs no writes.
            if !write && !parent.try_exists().map_err(storage_error)? {
                return Ok(Self { dir, owner_lock: None });
            }
            fs::create_dir_all(&parent).map_err(storage_error)?;
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(parent.join(".profiles.lock"))
                .map_err(storage_error)?;
            lock.lock().map_err(storage_error)?;
            let profiles = Self {
                dir,
                owner_lock: Some(lock),
            };
            if let Some(json) = read_optional(&profiles.pending_path())? {
                profiles.apply(&serde_json::from_str(&json).map_err(storage_error)?)?;
            }
            Ok(profiles)
        })
        .await
        .map_err(storage_error)?
    }

    fn pending_path(&self) -> PathBuf {
        self.dir.join(".pending.json")
    }

    fn index(&self) -> Result<ProfileIndex, AssistantError> {
        let json = if self.owner_lock.is_some() {
            read_optional(&self.dir.join("profile.json"))?
        } else {
            None
        };
        let Some(json) = json else {
            return Ok(ProfileIndex::default());
        };
        let index: ProfileIndex = serde_json::from_str(&json).map_err(storage_error)?;
        if index.schema_version != 1 {
            return Err(storage_error("Unsupported profile schema version"));
        }
        Ok(index)
    }

    pub(crate) fn rule(&self, driver: &str) -> Result<Option<String>, AssistantError> {
        if self.owner_lock.is_none() || !DRIVERS.contains(&driver) {
            return Ok(None);
        }
        Ok(read_optional(&self.dir.join(format!("{driver}.md")))?.filter(|text| !text.trim().is_empty()))
    }

    fn dto(driver: &str, settings: &DriverSettings, rule: Option<String>) -> DriverProfileDto {
        DriverProfileDto {
            driver_id: driver.into(),
            has_custom_rule: rule.is_some(),
            rule_content: rule.unwrap_or_default(),
            default_model_mode: settings.default_model_mode,
            default_model_value: settings.default_model_value.clone(),
            updated_at: settings.updated_at,
        }
    }

    pub(crate) fn list(&self) -> Result<std::collections::HashMap<String, DriverProfileDto>, AssistantError> {
        let index = self.index()?;
        let mut profiles = std::collections::HashMap::new();
        for driver in DRIVERS {
            let rule = self.rule(driver)?;
            let settings = index.drivers.get(driver);
            if settings.is_some() || rule.is_some() {
                profiles.insert(
                    driver.into(),
                    Self::dto(driver, settings.unwrap_or(&DriverSettings::default()), rule),
                );
            }
        }
        Ok(profiles)
    }

    pub(crate) fn put(
        &self,
        driver: &str,
        request: UpdateDriverProfileRequest,
    ) -> Result<DriverProfileDto, AssistantError> {
        let mut index = self.index()?;
        let settings = index.drivers.entry(driver.into()).or_default();
        if let Some(mode) = request.default_model_mode {
            settings.default_model_mode = mode;
        }
        if let Some(value) = request.default_model_value {
            settings.default_model_value = value.filter(|value| !value.trim().is_empty());
        }
        match settings.default_model_mode {
            DriverModelMode::Auto => settings.default_model_value = None,
            DriverModelMode::Fixed if settings.default_model_value.is_none() => {
                return Err(AssistantError::BadRequest(
                    "A fixed default model requires defaultModelValue".into(),
                ));
            }
            DriverModelMode::Fixed => {}
        }
        let rule = match request.rule_content {
            Some(value) => value.filter(|value| !value.trim().is_empty()),
            None => self.rule(driver)?,
        };
        settings.updated_at = Some(aionui_common::now_ms());
        let dto = Self::dto(driver, settings, rule.clone());
        self.commit(PendingChange {
            index,
            driver: driver.into(),
            rule,
        })?;
        Ok(dto)
    }

    pub(crate) fn delete(&self, driver: &str) -> Result<bool, AssistantError> {
        let mut index = self.index()?;
        let present = index.drivers.remove(driver).is_some()
            || self
                .dir
                .join(format!("{driver}.md"))
                .try_exists()
                .map_err(storage_error)?;
        if present {
            self.commit(PendingChange {
                index,
                driver: driver.into(),
                rule: None,
            })?;
        }
        Ok(present)
    }

    fn commit(&self, change: PendingChange) -> Result<(), AssistantError> {
        fs::create_dir_all(&self.dir).map_err(storage_error)?;
        atomic_write(
            &self.pending_path(),
            &serde_json::to_vec(&change).map_err(storage_error)?,
        )?;
        self.apply(&change)
    }

    fn apply(&self, change: &PendingChange) -> Result<(), AssistantError> {
        check_driver(&change.driver)?;
        let path = self.dir.join(format!("{}.md", change.driver));
        match &change.rule {
            Some(rule) => atomic_write(&path, rule.as_bytes())?,
            None => remove_file(&path)?,
        }
        atomic_write(
            &self.dir.join("profile.json"),
            &serde_json::to_vec_pretty(&change.index).map_err(storage_error)?,
        )?;
        remove_file(&self.pending_path())
    }

    pub(crate) fn remove_assistant(&self) -> Result<(), AssistantError> {
        match fs::remove_dir_all(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(storage_error(e)),
        }
    }
}
