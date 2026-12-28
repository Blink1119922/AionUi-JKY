use super::*;
use aionui_skill_runtime::{SkillUsageRecorder, SkillUse, SkillUseKind};
use chrono::{Days, FixedOffset, Months};
use sha2::{Digest, Sha256};

pub(super) fn now() -> chrono::DateTime<FixedOffset> {
    chrono::Utc::now().with_timezone(&FixedOffset::east_opt(9 * 3600).unwrap())
}
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct Bucket {
    pub sessions: usize,
    pub shows: u64,
    pub cats: u64,
    #[serde(default)]
    pub protocol_loads: usize,
    #[serde(default)]
    pub native_calls: usize,
    pub last_used_at: i64,
    conversations: Names,
    by_assistant: Map<String, u64>,
    by_driver: Map<String, u64>,
}
pub(super) type DaysMap = Map<String, Map<String, Bucket>>;
#[derive(Default)]
pub(crate) struct UsageBuffer {
    pub(super) pending: std::sync::Mutex<Map<(String, String), DaysMap>>,
}
impl SkillUsageRecorder for UsageBuffer {
    fn record(&self, u: SkillUse) {
        let time = now();
        let mut queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let b = queue
            .entry((u.user, time.format("%Y-%m").to_string()))
            .or_default()
            .entry(time.date_naive().to_string())
            .or_default()
            .entry(u.skill)
            .or_default();
        b.conversations
            .insert(format!("{:x}", Sha256::digest(u.conversation.as_bytes())));
        match u.kind {
            SkillUseKind::Show => b.shows += 1,
            SkillUseKind::Cat => b.cats += 1,
            SkillUseKind::ProtocolBody => b.protocol_loads += 1,
            SkillUseKind::NativeSkill => b.native_calls += 1,
        }
        b.last_used_at = b.last_used_at.max(time.timestamp_millis());
        if let Some(id) = u.assistant {
            *b.by_assistant.entry(id).or_default() += 1
        }
        *b.by_driver.entry(u.driver).or_default() += 1;
    }
}
fn merge(to: &mut DaysMap, from: &DaysMap) {
    for (day, skills) in from {
        let dest = to.entry(day.clone()).or_default();
        for (name, b) in skills {
            let a = dest.entry(name.clone()).or_default();
            a.conversations.extend(b.conversations.iter().cloned());
            a.sessions = a.conversations.len();
            a.shows += b.shows;
            a.cats += b.cats;
            a.protocol_loads += b.protocol_loads;
            a.native_calls += b.native_calls;
            a.last_used_at = a.last_used_at.max(b.last_used_at);
            for (id, n) in &b.by_assistant {
                *a.by_assistant.entry(id.clone()).or_default() += n
            }
            for (id, n) in &b.by_driver {
                *a.by_driver.entry(id.clone()).or_default() += n
            }
        }
    }
}
#[test]
fn old_shard_merges_all_channels_into_one_session_day() {
    let buffer = UsageBuffer::default();
    for kind in [
        SkillUseKind::Show,
        SkillUseKind::Cat,
        SkillUseKind::ProtocolBody,
        SkillUseKind::NativeSkill,
    ] {
        buffer.record(SkillUse {
            kind,
            skill: "foo".into(),
            user: "u".into(),
            conversation: "c".into(),
            assistant: None,
            driver: "claude".into(),
        });
    }
    let pending = buffer.pending.lock().unwrap();
    let delta = pending.values().next().unwrap();
    let date = delta.keys().next().unwrap();
    let mut shard: DaysMap =
        serde_json::from_value(json!({(date):{"foo":{"sessions":1,"shows":1,"cats":0,"lastUsedAt":1,
        "conversations":[format!("{:x}",Sha256::digest(b"c"))],"byDriver":{},"byAssistant":{}}}}))
        .unwrap();
    merge(&mut shard, delta);
    let b = &shard[date]["foo"];
    assert_eq!(
        (b.sessions, b.shows, b.cats, b.protocol_loads, b.native_calls),
        (1, 2, 1, 1, 1)
    );
}

pub(super) fn window(dir: &Path) -> Result<DaysMap> {
    let today = now().date_naive();
    let first = today - Days::new(29);
    let mut days = DaysMap::new();
    // A 30-day window spanning February can touch three monthly files.
    for month in (0..30)
        .map(|i| today - Days::new(i))
        .map(|d| d.format("%Y-%m").to_string())
        .collect::<Names>()
    {
        if let Some(shard) = load::<DaysMap>(&dir.join(format!("usage/{month}.json")))? {
            days.extend(shard)
        }
    }
    Ok(days
        .range(first.to_string()..=today.to_string())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect())
}

impl SkillGovernanceService {
    // Called under the governance mutex. Only the swap touches the hot read path.
    pub(super) fn flush(&self, user: &str, dir: &Path) -> Result<bool> {
        let mut wrote = false;
        let dir = dir.join("usage");
        loop {
            let item = {
                let mut q = self.usage.pending.lock().unwrap_or_else(|e| e.into_inner());
                let key = q.keys().find(|(u, _)| u == user).cloned();
                key.and_then(|k| q.remove_entry(&k))
            };
            let Some((key, delta)) = item else { break };
            let result = (|| -> Result<()> {
                self.install()?;
                let _guard = lock(&dir.join(".usage.lock"))?;
                let path = dir.join(format!("{}.json", key.1));
                let mut shard = load(&path)?.unwrap_or_default();
                merge(&mut shard, &delta);
                save(&path, &shard)
            })();
            if let Err(e) = result {
                merge(
                    self.usage
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(key)
                        .or_default(),
                    &delta,
                );
                return Err(e);
            }
            wrote = true;
        }
        if wrote {
            let cutoff = (now().date_naive() - Months::new(12)).format("%Y-%m.json").to_string();
            for entry in fs::read_dir(&dir)?.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.len() == 12
                    && name.as_ref() < cutoff.as_str()
                    && name.ends_with(".json")
                    && chrono::NaiveDate::parse_from_str(&format!("{}-01", name.trim_end_matches(".json")), "%Y-%m-%d")
                        .is_ok()
                {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(wrote)
    }
    pub(crate) async fn flush_all(&self, shutdown: bool) {
        let mut users: Names = self
            .usage
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .map(|(u, _)| u.clone())
            .collect();
        let now = now_ms();
        users.extend(
            self.deferred_exports
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(_, deadline)| shutdown || **deadline <= now)
                .map(|(u, _)| u.clone()),
        );
        for user in users {
            if let Err(e) = self.run(&user, Request::Flush).await {
                tracing::warn!(%e,"skill usage flush failed")
            }
        }
    }
}
