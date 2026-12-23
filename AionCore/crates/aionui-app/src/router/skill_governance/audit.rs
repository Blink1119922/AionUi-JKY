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
    v["coverage"]["runtimeLedger"] == true && v["coverage"]["memoryComplete"] == true && elapsed <= 30 * DAY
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

fn usage_count(days: &DaysMap, n: &str) -> (usize, u64, u64, usize, i64) {
    let mut totals = (0, 0, 0, 0, 0);
    for b in days.values().filter_map(|v| v.get(n)) {
        totals.0 += b.sessions;
        totals.1 += b.shows;
        totals.2 += b.cats;
        totals.3 += 1;
        totals.4 = totals.4.max(b.last_used_at);
    }
    totals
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
        let skills:Vec<_>=self.c.skills.iter().map(|(n,s)|json!({"name":n,"isBuiltin":s.row.source=="builtin","tier":self.state.tier(n),"indexLineChars":s.chars,"firstSeenAt":s.row.created_at,"associatedAssistantCount":self.c.attached(n).len()})).collect();
        let mut daily = json!({});
        for (date, skills) in self.days {
            for (n, b) in skills {
                daily[date][n] =
                    json!({"sessions":b.sessions,"shows":b.shows,"cats":b.cats,"lastUsedAt":b.last_used_at})
            }
        }
        save(
            &path,
            &json!({"schemaVersion":1,"installId":install.install_id,"exportId":export_id,"userDir":self.dir.file_name().unwrap().to_string_lossy(),"generatedAt":now().to_rfc3339(),"observationDays":self.state.observation_days,"ledgerStartedAt":install.ledger_started_at,"skills":skills,"dailyUsage":daily}),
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
        let snapshot = json!({"runId":v["runId"],"generatedAt":v["generatedAt"],"coverage":{"runtimeLedger":u["runtimeLedgerComplete"],"memoryComplete":p["memoryCoverage"]["complete"],"gaps":p["memoryCoverage"]["gaps"]},"skills":u["skills"],"suggestions":u["suggestions"]});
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
                || usage_count(self.days, n).0 != 0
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
        let (sessions, shows, cats, days, last) = usage_count(self.days, n);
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
        json!({"status":status,"runtimeSessions":sessions,"runtimeShowCount":shows,"runtimeCatCount":cats,"memorySessions":meta["memorySessions30d"].as_u64().unwrap_or_default(),"observedActiveDays":days.max(meta["observedActiveDays30d"].as_u64().unwrap_or_default() as usize),"lastUsedAt":last.max(meta["lastUsedAt"].as_i64().unwrap_or_default()),"ageDays":age,"observationDays":self.state.observation_days,"silentReadsUnobserved":true})
    }
}
