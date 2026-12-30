use aionui_auth::CurrentUser;
use aionui_system::background_tasks::{
    host::{BackgroundTaskHost, CronHost},
    registry::Registry,
    service::TaskCenter,
    types::*,
};
use async_trait::async_trait;
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};
use tower::ServiceExt;

const PRESET_REPORT_IDS: [(&str, &str); 6] = [
    ("dream_consolidation", "dream_consolidation"),
    ("jky_backup", "jky_backup"),
    ("backup_auto_cleanup", "backup_auto_cleanup"),
    ("aionui_cli_auto_update", "aionui_cli_auto_update"),
    ("test_health_nightly", "test_health"),
    ("periodic_governance_retro", "periodic_governance_retro"),
];

#[derive(Default)]
struct MemoryHost {
    reports: AtomicUsize,
    schedules: AtomicUsize,
    controls: AtomicUsize,
    running: AtomicBool,
    last_task_result: AtomicU32,
    scheduled: Option<ScheduledFixture>,
}

struct ScheduledFixture {
    reported: Value,
    live: Value,
}

#[async_trait]
impl BackgroundTaskHost for MemoryHost {
    async fn command(&self, s: &CommandSpec) -> Result<String> {
        if s.program == "fixture" {
            return Ok(json!({"status":"ok","summary":"fixture","level":"GREEN"}).to_string());
        }
        assert_eq!(s.args.last().unwrap(), "--no-aionui-cli");
        self.reports.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        let tasks = PRESET_REPORT_IDS.map(|(_, id)| {
            let mut task = json!({"id":id,"level":"GREEN","summary":id,"status":"reported",
                "last_run_at":"2026-12-02T12:00:00+09:00","next_run_at":"2026-12-02T13:00:00+09:00"});
            if id == "periodic_governance_retro"
                && let Some(scheduled) = &self.scheduled
            {
                task["scheduled_tasks"] = scheduled.reported.clone();
            }
            task
        });
        Ok(json!({"tasks":tasks}).to_string())
    }
    async fn scheduled(&self, _: &ScheduleSelector, act: Option<Action>) -> Result<Value> {
        self.schedules.fetch_add(1, Ordering::SeqCst);
        if act.is_some() {
            self.controls.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(scheduled) = &self.scheduled {
            return Ok(json!({"scheduledTasks": scheduled.live, "running": false, "missing": []}));
        }
        Ok(
            json!({"running":self.running.load(Ordering::SeqCst),"scheduledTasks":[{"uri":"fixture","state":"Ready","lastTaskResult":self.last_task_result.load(Ordering::SeqCst),"lastRunAt":"2026-12-02T04:00:00Z","nextRunAt":"2026-12-02T05:00:00Z"}],"missing":[]}),
        )
    }
}
#[async_trait]
impl CronHost for MemoryHost {
    async fn status(&self, _: &str, _: &CronSelector) -> Result<Value> {
        Ok(json!({"level":"RED","status":"error","summary":"fixture cron error","running":false}))
    }
    async fn action(&self, _: &str, _: &CronSelector, _: Action) -> Result<Value> {
        Ok(json!({"enabled":false}))
    }
}
fn fixture(isolated: bool) -> (tempfile::TempDir, Arc<TaskCenter>, Arc<MemoryHost>) {
    fixture_with_host(isolated, MemoryHost::default())
}

fn fixture_with_host(isolated: bool, host: MemoryHost) -> (tempfile::TempDir, Arc<TaskCenter>, Arc<MemoryHost>) {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(host);
    let center = TaskCenter::new(Registry::new(dir.path()), host.clone(), host.clone(), isolated);
    (dir, Arc::new(center), host)
}

#[tokio::test]
async fn concurrent_requests_share_one_report_and_cache_all_preset_select_ids() {
    let (_dir, s, host) = fixture(false);
    let (a, b) = tokio::join!(s.status("u", true), s.status("u", true));
    let a = a.unwrap();
    assert_eq!(a, b.unwrap());
    assert_eq!(host.reports.load(Ordering::SeqCst), 1);
    assert_eq!(a["overallLevel"], "RED");
    assert_eq!(a["tasks"][0]["lastRunAt"], "2026-12-02T04:00:00Z");
    assert_eq!(a["tasks"][0]["nextRunAt"], "2026-12-02T13:00:00+09:00");
    assert_eq!(
        a["counts"],
        json!({"total":6,"red":1,"green":5,"yellow":0,"inactive":0})
    );
    for (id, select_id) in PRESET_REPORT_IDS {
        let d = s.detail("u", id).await.unwrap();
        assert_eq!(d["probeResults"][0]["result"]["summary"], select_id);
        assert_eq!(d["probeResults"][0]["probe"]["selectId"], select_id);
    }
    assert_eq!(host.reports.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interrupted_backup_schedule_is_a_warning_when_its_report_is_healthy() {
    let (_dir, center, host) = fixture(false);
    host.last_task_result.store(0xC000_013A, Ordering::SeqCst);
    let detail = center.detail("u", "jky_backup").await.unwrap();
    assert_eq!(detail["level"], "YELLOW");
    assert_eq!(detail["probeResults"][0]["result"]["level"], "GREEN");
    assert_eq!(detail["probeResults"][1]["result"]["status"], "warning");
}

#[tokio::test]
async fn scheduled_detail_merges_report_and_live_rows_without_restoring_stale_dates() {
    for (report_time, live_time) in [
        ("1999-11-30T00:00:00.0000000", Value::Null),
        ("2026-12-02T04:00:00Z", json!({})),
    ] {
        let reported = json!([{
            "uri": "/aimaintenance/dailygovernancecheck",
            "task_path": "\\AIMaintenance\\",
            "task_name": "DailyGovernanceCheck",
            "state": "Ready",
            "last_run_time": report_time,
            "next_run_time": "2026-12-02T05:00:00Z",
            "last_task_result": 0,
            "last_task_result_hex": "0x0"
        }]);
        let live = json!([{
            "uri": "\\AIMaintenance\\DailyGovernanceCheck",
            "state": "Disabled",
            "lastRunAt": live_time,
            "nextRunAt": {},
            "lastTaskResult": 267011
        }]);
        let (_dir, center, _) = fixture_with_host(
            false,
            MemoryHost {
                scheduled: Some(ScheduledFixture {
                    reported: reported.clone(),
                    live: live.clone(),
                }),
                ..Default::default()
            },
        );
        let detail = center.detail("u", "periodic_governance_retro").await.unwrap();
        assert_eq!(
            detail["scheduledTasks"],
            json!([{
                "uri": "\\AIMaintenance\\DailyGovernanceCheck",
                "taskPath": "\\AIMaintenance\\",
                "taskName": "DailyGovernanceCheck",
                "state": "Disabled",
                "lastRunAt": null,
                "nextRunAt": null,
                "lastTaskResult": 267011,
                "lastTaskResultHex": "0x41303"
            }])
        );
        assert_eq!(
            detail["probeResults"][0]["result"]["details"]["scheduled_tasks"],
            reported
        );
        assert_eq!(detail["probeResults"][1]["result"]["details"]["scheduledTasks"], live);
    }
}

#[tokio::test]
async fn scheduled_detail_normalizes_missing_and_malformed_time_fields() {
    let (_dir, center, _) = fixture_with_host(
        false,
        MemoryHost {
            scheduled: Some(ScheduledFixture {
                reported: json!([{
                    "task_path": "/AIMaintenance/",
                    "task_name": "WeeklyGovernanceRetro",
                    "state": "Ready",
                    "last_run_time": "2026-12-08T04:00:00Z",
                    "next_run_time": "2026-12-09T05:00:00Z",
                    "last_task_result": 0
                }, {
                    "task_path": "/AIMaintenance/",
                    "task_name": "ReportOnly",
                    "last_run_time": "1999-11-30T00:00:00.0000000",
                    "next_run_time": "   "
                }]),
                live: json!([{
                    "uri": "\\AIMaintenance\\WeeklyGovernanceRetro",
                    "lastRunAt": {}
                }, {
                    "uri": "\\AIMaintenance\\DailyGovernanceCheck",
                    "lastRunAt": "2026-12-08T04:00:00Z",
                    "nextRunAt": {}
                }]),
            }),
            ..Default::default()
        },
    );
    let detail = center.detail("u", "periodic_governance_retro").await.unwrap();
    let tasks = detail["scheduledTasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 3);
    assert_eq!(tasks[0]["uri"], "\\AIMaintenance\\WeeklyGovernanceRetro");
    assert_eq!(tasks[0]["state"], "Ready");
    assert_eq!(tasks[0]["lastTaskResult"], 0);
    assert_eq!(tasks[0]["lastRunAt"], "2026-12-08T04:00:00Z");
    assert_eq!(tasks[0]["nextRunAt"], "2026-12-09T05:00:00Z");
    assert_eq!(tasks[1]["lastRunAt"], "2026-12-08T04:00:00Z");
    assert_eq!(tasks[1].get("nextRunAt"), Some(&Value::Null));
    assert_eq!(tasks[2]["uri"], "\\AIMaintenance\\ReportOnly");
    assert_eq!(tasks[2].get("lastRunAt"), Some(&Value::Null));
    assert_eq!(tasks[2].get("nextRunAt"), Some(&Value::Null));
}

#[cfg(windows)]
#[tokio::test]
async fn scheduled_powershell_serializes_never_run_and_unscheduled_as_null() {
    use std::process::Stdio;

    let stubs = r#"
function Get-ScheduledTask {
    [pscustomobject]@{TaskPath='\AIMaintenance\';TaskName='DailyGovernanceCheck';State='Disabled'}
}
function Get-ScheduledTaskInfo($InputObject) {
    [pscustomobject]@{
        LastRunTime=[datetime]::new(1999,11,30)
        NextRunTime=[datetime]::new(1,1,1)
        LastTaskResult=267011
    }
}
"#;
    let script = format!("{stubs}\n{}", include_str!("../src/background_tasks/scheduled.ps1"));
    let mut command = aionui_runtime::Builder::clean_cli("powershell.exe");
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &script])
        .env(
            "AIONUI_BACKGROUND_SCHEDULE",
            json!({"selector": {"tasks": ["\\AIMaintenance\\DailyGovernanceCheck"]}, "action": null}).to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = command.spawn().unwrap().wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    let tasks = response["scheduledTasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].get("lastRunAt"), Some(&Value::Null));
    assert_eq!(tasks[0].get("nextRunAt"), Some(&Value::Null));
}

#[tokio::test]
async fn resident_editor_spec_round_trips_to_list_status() {
    let (dir, center, _) = fixture(false);
    let receipt = dir.path().join("receipt");
    let mut spec = json!({
        "id": "resident_task", "name": "Resident task", "mode": "resident", "description": null,
        "probes": [{"kind": "file_freshness", "path": receipt, "maxAgeMinutes": 5}]
    });
    center
        .registry
        .add_http(serde_json::from_value(spec.clone()).unwrap(), None)
        .unwrap();
    let list_item = async || {
        let status = center.status("u", true).await.unwrap();
        status["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "resident_task")
            .unwrap()
            .clone()
    };
    let missing = list_item().await;
    assert_eq!(missing["mode"], "resident");
    assert_eq!(missing["description"], "");
    assert_eq!(missing["enabled"], true);
    assert_eq!(missing["level"], "YELLOW");

    std::fs::write(receipt, "").unwrap();
    let fresh = list_item().await;
    assert_eq!(fresh["level"], "GREEN");
    assert_eq!(fresh["details"]["maxAgeMinutes"], 5);

    spec.as_object_mut().unwrap().remove("description");
    spec["enabled"] = json!(false);
    center
        .registry
        .update_http("resident_task", serde_json::from_value(spec).unwrap(), None)
        .unwrap();
    let disabled = list_item().await;
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["description"], "");
    assert_eq!(disabled.get("details"), Some(&Value::Null));
}

#[tokio::test]
async fn action_preflight_confirmation_running_unbound_and_receipt() {
    let (_dir, s, host) = fixture(false);
    let mut legacy = s.registry.read().unwrap().task("backup_auto_cleanup").unwrap().clone();
    legacy.id = "hot_state_mirror".into();
    legacy.actions.get_mut(&Action::Pause).unwrap().confirm_warning = Some("常驻镜像".into());
    s.registry.add(legacy, None).unwrap();
    let err = s
        .action("u", "hot_state_mirror", Action::Pause, false)
        .await
        .unwrap_err();
    assert_eq!((err.status, err.code), (428, "BACKGROUND_TASK_CONFIRMATION_REQUIRED"));
    assert!(err.details.unwrap()["warning"].as_str().unwrap().contains("常驻"));
    assert_eq!(host.controls.load(Ordering::SeqCst), 0);
    s.action("u", "hot_state_mirror", Action::Pause, true).await.unwrap();
    host.running.store(true, Ordering::SeqCst);
    assert_eq!(
        s.action("u", "jky_backup", Action::RunNow, true)
            .await
            .unwrap_err()
            .code,
        "BACKGROUND_TASK_ALREADY_RUNNING"
    );
    let mut monitor = s.registry.read().unwrap().task("jky_backup").unwrap().clone();
    monitor.id = "readonly_monitor".into();
    monitor.actions.clear();
    s.registry.add(monitor, None).unwrap();
    assert_eq!(
        s.action("u", "readonly_monitor", Action::Pause, true)
            .await
            .unwrap_err()
            .code,
        "BACKGROUND_TASK_ACTION_NOT_BOUND"
    );
    assert_eq!(host.controls.load(Ordering::SeqCst), 1);
    assert_eq!(
        s.detail("u", "hot_state_mirror").await.unwrap()["recentRuns"][0]["success"],
        true
    );
}

#[tokio::test]
async fn manual_registry_change_invalidates_status_even_when_revision_stays_the_same() {
    let (_dir, center, _) = fixture(false);
    let before = center.status("owner", false).await.unwrap();
    let mut registry = center.registry.read().unwrap();
    registry.tasks[0].name = "Renamed directly on disk".to_owned();
    std::fs::write(
        center.registry.directory.join("registry.json"),
        serde_json::to_vec(&registry).unwrap(),
    )
    .unwrap();
    let after = center.status("owner", false).await.unwrap();
    assert_eq!(after["revision"], before["revision"]);
    assert_eq!(after["tasks"][0]["name"], "Renamed directly on disk");
}

#[tokio::test]
async fn isolated_status_and_actions_never_call_host() {
    let (_dir, s, host) = fixture(true);
    let spec = json!({"id":"command","name":"command","probes":[{"kind":"command","program":"fixture","args":[]}],
        "actions":{"runNow":{"kind":"command","program":"fixture","args":[]}}});
    s.registry.add(serde_json::from_value(spec).unwrap(), None).unwrap();
    let status = s.status("u", true).await.unwrap();
    assert_eq!(status["counts"]["inactive"], PRESET_REPORT_IDS.len());
    for id in ["jky_backup", "command"] {
        let d = s.detail("u", id).await.unwrap();
        assert_eq!(d["level"], "INACTIVE");
        assert_eq!(
            d["probeResults"][0]["result"]["details"]["code"],
            "ISOLATED_RUNTIME_FORBIDDEN"
        );
        assert_eq!(s.action("u", id, Action::RunNow, true).await.unwrap_err().status, 403);
    }
    assert_eq!(host.schedules.load(Ordering::SeqCst), 0);
    assert_eq!(host.reports.load(Ordering::SeqCst), 0);
    assert_eq!(
        s.action("u", "aionui_cli_auto_update", Action::Pause, true)
            .await
            .unwrap()["success"],
        true
    );
}

#[tokio::test]
async fn optional_action_body_accepts_empty_json_and_rejects_non_json_confirmation() {
    let (_dir, s, host) = fixture(false);
    let app = aionui_system::background_tasks::routes::background_task_routes(s)
        .layer(Extension(CurrentUser::local_default()));
    for (body, mime, expected) in [
        ("", "application/json", 428),
        (r#"{"confirm":true}"#, "text/plain", 415),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri("/api/background-tasks/tasks/backup_auto_cleanup/actions/run_now")
            .header("content-type", mime)
            .body(Body::from(body))
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status().as_u16(), expected);
    }
    assert_eq!(host.controls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn http_edits_retain_local_command_bindings_and_cannot_move_an_action_into_a_probe() {
    use aionui_system::background_tasks::routes::background_task_routes;
    let (dir, s, _) = fixture(false);
    let app = background_task_routes(s.clone()).layer(Extension(CurrentUser::local_default()));
    async fn call(app: &axum::Router, method: &str, path: &str, v: Value) -> (u16, Value) {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/background-tasks/{path}"))
                    .header("content-type", "application/json")
                    .body(Body::from(v.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status().as_u16();
        let body = to_bytes(r.into_body(), 512 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }
    let mut spec = json!({"id":"fixture","name":"Receipt","probes":[{"kind":"file_freshness","path":dir.path().join("absent"),"maxAgeMinutes":5,"missingLevel":"YELLOW"}],
        "actions":{"pause":{"kind":"command","program":"fixture","args":["pause"]}}});
    let (code, body) = call(&app, "POST", "tasks", json!({"spec":spec})).await;
    assert_eq!(code, 403);
    assert_eq!(body["code"], "BACKGROUND_TASK_COMMAND_REQUIRES_LOCAL_CLI");
    s.registry
        .add(serde_json::from_value(spec.clone()).unwrap(), None)
        .unwrap();
    spec["name"] = json!("Renamed");
    assert_eq!(call(&app, "PUT", "tasks/fixture", json!({"spec":spec})).await.0, 200);
    let d = s.detail("u", "fixture").await.unwrap();
    assert_eq!(d["level"], "YELLOW");
    let mut toggled = spec.clone();
    toggled["enabled"] = json!(false);
    assert_eq!(call(&app, "PUT", "tasks/fixture", json!({"spec":toggled})).await.0, 403);
    let mut moved = spec.clone();
    moved["probes"] = json!([spec["actions"]["pause"]]);
    assert_eq!(call(&app, "PUT", "tasks/fixture", json!({"spec":moved})).await.0, 403);
    spec["actions"]["pause"]["args"] = json!(["different"]);
    assert_eq!(call(&app, "PUT", "tasks/fixture", json!({"spec":spec})).await.0, 403);
    assert_eq!(
        call(&app, "POST", "tasks/fixture/actions/pause", json!({})).await.0,
        200
    );
    assert_eq!(call(&app, "DELETE", "tasks/fixture", json!({})).await.0, 200);
}
