use super::*;
use sha2::{Digest, Sha256};
use usage::{DaysMap, now};

pub(super) fn hash(payload: &Value) -> Result<String> {
    fn normalize(v: &Value) -> Result<Value> {
        Ok(match v {
            Value::Object(obj) => {
                let sorted: Map<_, _> = obj.iter().map(|(k, v)| Ok((k, normalize(v)?))).collect::<Result<_>>()?;
                serde_json::to_value(sorted)?
            }
            Value::Array(a) => Value::Array(a.iter().map(normalize).collect::<Result<_>>()?),
            Value::Number(n) if !n.is_i64() => return Err(bad("Expected signed integer")),
            _ => v.clone(),
        })
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&normalize(payload)?)?)
    ))
}
#[test]
fn python_vector() {
    assert_eq!(
        hash(&json!({"技能":{"z":-1},"a":[0,1,true,null]})).unwrap(),
        "6c18fca6f90515df33bd07d21b2a9bcd98244514f4dc8b1fc71ca4f75bea36c1"
    );
    assert!(hash(&json!({"a":[1.0]})).is_err());
}
#[test]
fn python_nested_vector() {
    let payload = json!({
        "memoryCoverage":{"scannedSessions":812,"observed":{"scanned":812,"listed":3623},"gaps":["index_lagging","source_blind"],"complete":false},
        "eligibility":{"ledgerReadyAtMs":1800497401035i64,"eligible":false,"blockers":["source_blind"]},
        "assets":{"summary":{"unionCount":76},"findings":[{"skillName":"handoff","severity":"attention","code":"catalog_stale"}]}
    });
    assert_eq!(
        hash(&payload).unwrap(),
        "8709b4b25e4228d74c55887a8f20a5b6f646d832394b3654a29a7a067e19f8c8"
    );
    assert!(hash(&json!({"assets":[u64::MAX]})).is_err());
}

const DAY: i64 = 86_400_000;
fn age(first: i64) -> i64 {
    now_ms().saturating_sub(first).max(0) / DAY
}
fn generated(v: &Value) -> Result<i64> {
    let ms = chrono::DateTime::parse_from_rfc3339(v["generatedAt"].as_str().ok_or_else(|| bad("Missing timestamp"))?)
        .map_err(|_| bad("Invalid timestamp"))?
        .timestamp_millis();
    if ms > now_ms() + 300_000 {
        return Err(bad("Future report"));
    }
    Ok(ms)
}
pub(super) fn has_coverage(v: &Value) -> bool {
    generated(v).is_ok_and(|stamp| complete(v, now_ms() - stamp))
}
fn complete(v: &Value, elapsed: i64) -> bool {
    let coverage = &v["coverage"];
    coverage["runtimeLedger"] == true
        && coverage["memoryComplete"] == true
        && elapsed <= 30 * DAY
        && (coverage["gaps"].is_null() || coverage["gaps"] == json!([]))
        && v.get("eligibility")
            .is_none_or(|e| e["eligible"] == true && e["blockers"] == json!([]))
}

// Missing directories are legitimate on the first export. Inspect existing
// ancestors from the root down before following any child path.
fn check_exchange(exchange: &Path) -> Result<()> {
    if !exchange.is_absolute() || exchange.components().any(|c| c == std::path::Component::ParentDir) {
        return Err(bad("Unsafe audit directory"));
    }
    let exports = exchange.join("exports");
    for p in exports.ancestors().collect::<Vec<_>>().into_iter().rev() {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() && !cold::reparse(&m) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            _ => return Err(bad("Unsafe audit directory")),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Totals {
    sessions: usize,
    shows: u64,
    cats: u64,
    protocol: usize,
    native: usize,
    active_mask: u64,
    last: i64,
}
fn usage_count(days: &DaysMap, n: &str, today: chrono::NaiveDate) -> Totals {
    let mut totals = Totals::default();
    for (day, skills) in days {
        let Some(b) = skills.get(n) else { continue };
        totals.sessions += b.sessions;
        totals.shows += b.shows;
        totals.cats += b.cats;
        totals.protocol += b.protocol_loads;
        totals.native += b.native_calls;
        if (b.sessions > 0 || b.shows > 0 || b.cats > 0 || b.protocol_loads > 0 || b.native_calls > 0)
            && let Ok(date) = day.parse::<chrono::NaiveDate>()
            && let offset @ 0..=29 = (today - date).num_days()
        {
            totals.active_mask |= 1 << offset;
        }
        totals.last = totals.last.max(b.last_used_at);
    }
    totals
}

const MONTH_MASK: u64 = (1 << 30) - 1;
const WEEK_MASK: u64 = (1 << 7) - 1;

fn memory_mask(meta: &Value) -> Option<u64> {
    meta["memoryActiveDayMask30d"].as_u64().filter(|&m| m <= MONTH_MASK)
}

fn active_days(
    totals: &Totals,
    audit: &Value,
    n: &str,
    time: chrono::DateTime<chrono::FixedOffset>,
) -> (u64, u64, u64) {
    let meta = &audit["skills"][n];
    let count = |bits: u64| u64::from(bits.count_ones());
    if let Some(mask) = memory_mask(meta)
        && let Some(stamp) = audit["generatedAt"].as_str()
        && let Ok(anchor) = chrono::DateTime::parse_from_rfc3339(stamp)
    {
        // Bit zero is the Tokyo calendar date at generation, even for UTC timestamps.
        let shift = (time.date_naive() - anchor.with_timezone(time.offset()).date_naive()).num_days();
        let memory = match shift {
            0..=29 => (mask << shift) & MONTH_MASK,
            -29..=-1 => mask >> -shift,
            _ => 0,
        };
        let union = totals.active_mask | memory;
        return (count(union), count(union & WEEK_MASK), count(memory));
    }
    // Legacy reports only provide counts, so we cannot resolve overlapping days.
    let observed = |key: &str, bits| count(bits).max(meta[key].as_u64().unwrap_or_default());
    (
        observed("observedActiveDays30d", totals.active_mask),
        observed("observedActiveDays7d", totals.active_mask & WEEK_MASK),
        meta["memoryActiveDays30d"].as_u64().unwrap_or_default(),
    )
}

fn manifest_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Scan the trusted corpus independently of which variant won catalog resolution.
fn builtin_hashes(root: &Path) -> Map<String, String> {
    let mut hashes = Map::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !cold::reparse(&m)) {
            continue;
        }
        if let Some(text) = catalog_manifest(&dir) {
            if let Some((name, _)) = parse_frontmatter_fields(&text) {
                let key = if name.is_empty() {
                    dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
                } else {
                    name
                };
                hashes.insert(key, manifest_hash(&text));
            }
            continue;
        }
        if let Ok(entries) = fs::read_dir(dir) {
            dirs.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }
    hashes
}

pub(super) struct Audit<'a> {
    pub dir: &'a Path,
    pub state: &'a Settings,
    pub c: &'a Catalog,
    pub days: &'a DaysMap,
}
impl Audit<'_> {
    fn export_path(&self, exchange: &Path) -> PathBuf {
        exchange
            .join("exports")
            .join(self.dir.file_name().unwrap())
            .with_extension("json")
    }
    pub fn export(&self, svc: &SkillGovernanceService, force: bool) -> Result<Option<i64>> {
        let Some(exchange) = &svc.config()?.exchange_dir else {
            return Ok(None);
        };
        check_exchange(exchange)?;
        let install = svc.install()?;
        let path = self.export_path(exchange);
        let mut ids: Map<String, i64> = load(&self.dir.join("export-ids.json"))?.unwrap_or_default();
        // Coalesce repeated overview-triggered flushes without dropping their final update.
        if !force
            && path.is_file()
            && let Some(last) = ids.values().max()
            && now_ms() - last < 5_000
        {
            return Ok(Some(last + 5_000));
        }
        let export_id = uuid();
        ids.retain(|_, t| now_ms() - *t < 32 * DAY);
        ids.insert(export_id.clone(), now_ms());
        save(&self.dir.join("export-ids.json"), &ids)?;
        let skills:Vec<_>=self.c.skills.iter().map(|(n,s)|{
            let text=catalog_manifest(Path::new(&s.row.path));
            let matches=text.as_deref().and_then(parse_frontmatter_fields).map(|(_,d)|s.row.description.as_ref()==Some(&d));
            json!({"name":n,"isBuiltin":s.row.source=="builtin","tier":self.state.tier(n),
                "indexLineChars":s.chars,"firstSeenAt":s.row.created_at,"associatedAssistantCount":self.c.attached(n).len(),
                "isAutoInject":self.c.auto.contains(n),"diskDescriptionMatches":matches,
                "manifestSha256":text.as_deref().map(manifest_hash)})
        }).collect();
        let mut daily = json!({});
        for (date, skills) in self.days {
            for (n, b) in skills {
                daily[date][n] = json!({"sessions":b.sessions,"shows":b.shows,"cats":b.cats,"lastUsedAt":b.last_used_at,
                    "protocolLoads":b.protocol_loads,"nativeCalls":b.native_calls})
            }
        }
        save(
            &path,
            &json!({"schemaVersion":1,"installId":install.install_id,"exportId":export_id,
            "userDir":self.dir.file_name().unwrap().to_string_lossy(),"generatedAt":now().to_rfc3339(),
            "observationDays":self.state.observation_days,"ledgerStartedAt":install.ledger_started_at,
            "skills":skills,"dailyUsage":daily,"hiddenSkills":self.c.hidden.values().collect::<Vec<_>>(),
            "builtinSkillHashes":builtin_hashes(&svc.builtin),"channelStartedAt":{"showCat":install.ledger_started_at,
                "protocolBody":install.relay_started_at,"nativeSkill":install.relay_started_at}}),
        )?;
        Ok(None)
    }
    pub fn refresh(&self, svc: &SkillGovernanceService) -> Result<&'static str> {
        let Some(exchange) = &svc.config()?.exchange_dir else {
            return Ok("isolated_disabled");
        };
        check_exchange(exchange)?;
        let path = exchange.join("daily-suggestions.json");
        let limit = 4 * 1024 * 1024;
        let m = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("no_staging_file"),
            other => other?,
        };
        if !m.is_file() || cold::reparse(&m) || m.len() > limit {
            return Err(bad("Unsafe audit file"));
        }
        use std::io::Read;
        let mut bytes = vec![];
        fs::File::open(&path)?.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(bad("Oversized audit"));
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| bad("Invalid audit JSON"))?;
        let p = &v["payload"];
        let key = self.dir.file_name().unwrap().to_string_lossy();
        let u = &p["users"][key.as_ref()];
        let install: Option<Install> = load(&svc.root.join("install.json"))?;
        let ids: Map<String, i64> = load(&self.dir.join("export-ids.json"))?.unwrap_or_default();
        let stamp = generated(&v)?;
        if v["schemaVersion"] != 1
            || v["producer"] != "jky-governance-daily"
            || v["runId"].as_str().is_none_or(str::is_empty)
            || p["windowDays"] != 30
            || v["payloadSha256"] != hash(p)?
            || now_ms() - stamp > 30 * DAY
            || install.is_none_or(|i| u["installId"] != i.install_id)
            || !ids.contains_key(u["exportId"].as_str().unwrap_or_default())
            || !u["skills"].is_object()
            || !u["suggestions"].is_array()
            || !p["memoryCoverage"]["complete"].is_boolean()
            || !u["runtimeLedgerComplete"].is_boolean()
        {
            return Err(bad("Invalid audit source, payload or age"));
        }
        let dest = self.dir.join("audit-snapshot.json");
        if let Some(old) = load::<Value>(&dest)?
            && (old["runId"] == v["runId"] || generated(&old)? > stamp)
        {
            return Ok("already_latest");
        }
        let memory = &p["memoryCoverage"];
        let mut snapshot = json!({"runId":v["runId"],"generatedAt":v["generatedAt"],
            "coverage":{"runtimeLedger":u["runtimeLedgerComplete"],"memoryComplete":memory["complete"],"gaps":memory["gaps"]},
            "skills":u["skills"],"suggestions":u["suggestions"]});
        for key in ["observed", "scannedSessions"] {
            if let Some(value) = memory.get(key) {
                snapshot["coverage"][key] = value.clone();
            }
        }
        for key in ["eligibility", "assets"] {
            if let Some(value) = u.get(key) {
                snapshot[key] = value.clone();
            }
        }
        save(&dest, &self.filter(snapshot)?)?;
        Ok("ingested")
    }
    fn filter(&self, mut v: Value) -> Result<Value> {
        let elapsed = now_ms() - generated(&v)?;
        v["stale"] = json!(elapsed > 7 * DAY);
        let complete = complete(&v, elapsed);
        let mut out = vec![];
        let mut seen = Names::new();
        for s in v["suggestions"].as_array().into_iter().flatten() {
            let Some(id) = s["id"].as_str() else { continue };
            let Some(n) = s["skillName"].as_str() else { continue };
            let Some(skill) = self.c.skills.get(n) else { continue };
            let meta = &v["skills"][n];
            if !complete
                || !seen.insert(id.into())
                || s["action"] != "demote_to_dormant"
                || s["reason"] != "unused_30d"
                || self.state.tier(n) != "role"
                || skill.row.source == "builtin"
                || age(skill.row.created_at) < self.state.observation_days as i64
                || meta["status"] != "ok"
                || meta["memorySessions30d"] != 0
                || meta["runtimeSessions30d"] != 0
                || memory_mask(meta).is_some_and(|mask| mask != 0)
                || usage_count(self.days, n, now().date_naive()).active_mask != 0
                || [
                    "observedActiveDays30d",
                    "observedActiveDays7d",
                    "memoryActiveDays30d",
                    "memoryActiveDays7d",
                ]
                .iter()
                .any(|key| meta.get(*key).is_some_and(|v| v != 0))
            {
                continue;
            }
            let ids = self.c.attached(n);
            out.push(json!({"id":id,"skillName":n,"action":"demote_to_dormant","reason":"unused_30d","estimatedSavedChars":skill.chars*ids.len() as i64,"affectedAssistantIds":ids,"canSuggestArchive":ids.is_empty()&&skill.row.source=="user"}));
        }
        v["suggestions"] = json!(out);
        Ok(v)
    }
    pub fn snapshot(&self) -> Result<Value> {
        match load(&self.dir.join("audit-snapshot.json"))? {
            Some(v) => self.filter(v),
            None => Ok(Value::Null),
        }
    }
    pub fn usage(&self, n: &str, audit: &Value, complete: bool) -> Value {
        let time = now();
        let totals = usage_count(self.days, n, time.date_naive());
        let meta = &audit["skills"][n];
        let age = age(self.c.skills[n].row.created_at);
        let status = if self.state.tier(n) == "core" {
            "exempt"
        } else if age < self.state.observation_days as i64 {
            "observing"
        } else if !complete {
            "insufficient_data"
        } else {
            meta["status"].as_str().unwrap_or("insufficient_data")
        };
        let memory_last = meta["memoryLastUsedAt"].as_i64().filter(|v| *v > 0);
        let (observed, recent, memory) = active_days(&totals, audit, n, time);
        json!({"status":status,"runtimeSessions":totals.sessions,"runtimeShowCount":totals.shows,
            "runtimeCatCount":totals.cats,"runtimeProtocolLoads":totals.protocol,"runtimeNativeCalls":totals.native,
            "memorySessions":meta["memorySessions30d"].as_u64().unwrap_or_default(),
            "memoryActiveDays30d":memory,
            "memoryLastUsedAt":memory_last,"observedActiveDays":observed,
            "observedActiveDays7d":recent,
            "lastUsedAt":totals.last.max(meta["lastUsedAt"].as_i64().unwrap_or_default()).max(memory_last.unwrap_or_default()),
            "ageDays":age,"observationDays":self.state.observation_days,"silentReadsUnobserved":true})
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    fn counts(today: &str, generated: &str, local: &[&str], meta: Value) -> (u64, u64, u64) {
        let time = chrono::DateTime::parse_from_rfc3339(&format!("{today}T23:59:00+09:00")).unwrap();
        let mut days = DaysMap::new();
        for day in local {
            days.entry((*day).into())
                .or_default()
                .entry("foo".into())
                .or_default()
                .shows = 1;
        }
        let audit = json!({"generatedAt":generated,"skills":{"foo":meta}});
        active_days(&usage_count(&days, "foo", time.date_naive()), &audit, "foo", time)
    }

    #[test]
    fn new_local_day_extends_memory_history() {
        let meta = json!({"memoryActiveDayMask30d":1,"observedActiveDays30d":1,"observedActiveDays7d":1,"memoryActiveDays30d":1});
        assert_eq!(
            counts("2026-12-26", "2026-12-25T10:00:00+09:00", &["2026-12-26"], meta),
            (2, 2, 1)
        );
    }

    #[test]
    fn week_rolls_forward_from_tokyo_snapshot_date() {
        let meta = json!({"memoryActiveDayMask30d":96,"observedActiveDays30d":2,"observedActiveDays7d":2,"memoryActiveDays30d":2});
        assert_eq!(counts("2026-12-27", "2026-12-25T15:00:00Z", &[], meta), (2, 1, 2));
    }

    #[test]
    fn same_day_counts_once() {
        let meta = json!({"memoryActiveDayMask30d":1,"memoryActiveDays30d":1});
        assert_eq!(
            counts("2026-12-26", "2026-12-26T10:00:00+09:00", &["2026-12-26"], meta),
            (1, 1, 1)
        );
    }

    #[test]
    fn missing_or_invalid_mask_preserves_legacy_maxima() {
        let mut meta = json!({"observedActiveDays30d":4,"observedActiveDays7d":1,"memoryActiveDays30d":3});
        for mask in [None, Some(-1), Some(1 << 30)] {
            if let Some(value) = mask {
                meta["memoryActiveDayMask30d"] = json!(value);
            }
            assert_eq!(
                counts(
                    "2026-12-26",
                    "2026-12-25T10:00:00+09:00",
                    &["2026-12-25", "2026-12-26"],
                    meta.clone()
                ),
                (4, 2, 3)
            );
        }
    }

    #[test]
    fn month_expires_and_midnight_skew_excludes_future_days() {
        let meta = json!({"memoryActiveDayMask30d":(1 << 29) | 1,"memoryActiveDays30d":2});
        assert_eq!(
            counts("2026-12-27", "2026-12-26T10:00:00+09:00", &[], meta.clone()),
            (1, 1, 1)
        );
        assert_eq!(counts("2026-12-27", "2026-11-27T23:59:00+09:00", &[], meta), (0, 0, 0));
        assert_eq!(
            counts(
                "2026-12-26",
                "2026-12-27T00:01:00+09:00",
                &[],
                json!({"memoryActiveDayMask30d":3})
            ),
            (1, 1, 1)
        );
    }
}
