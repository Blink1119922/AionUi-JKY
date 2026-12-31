use super::*;
use crate::ports::AgentTurnStatus;
use crate::work_coordinator::{BatchInterruptMetadata, StopIntent};
use aionui_common::TurnEndCause;
pub(super) fn seat() -> TeamSeatIdentity {
    TeamSeatIdentity {
        user_id: "u".into(),
        team_id: "a".into(),
        slot_id: "s".into(),
        session_generation: "gen".into(),
        credential_version: 1,
        conversation_id: "c".into(),
    }
}
pub(super) fn req(key: &str) -> Request {
    Request {
        target_team_id: "b".into(),
        idempotency_key: key.into(),
        reason: "urgent".into(),
        summary: "help".into(),
        resource: None,
        coord_msg_id: None,
    }
}
fn add(state: &mut store::State, req: Request, time: i64) -> Result<Value> {
    state.accept(&seat(), req, Ok(("lead".into(), Status::QueuedDormant)), time)
}
#[test]
fn only_unique_lead_or_deputy() {
    let mut a: TeamAgent =
        serde_json::from_value(json!({"name":"x","role":"teammate","slot_id":"s","conversation_id":"c","backend":"x"}))
            .unwrap();
    let mut l = a.clone();
    l.slot_id = "other".into();
    l.role = TeammateRole::Lead;
    assert!(lead(&[]).is_err());
    assert!(lead(&[l.clone(), l.clone()]).is_err());
    assert!(!allowed(&[l.clone(), a.clone()], &seat()));
    a.deputy = true;
    assert!(allowed(&[l.clone(), a.clone()], &seat()));
    assert!(!allowed(&[a.clone()], &seat()));
    a.role = TeammateRole::Lead;
    a.deputy = false;
    assert!(allowed(&[a], &seat()));
}
#[test]
fn handoff_deduplicates_and_obeys_cooldown() {
    let root = tempfile::tempdir().unwrap();
    Store::new(root.path())
        .transact("u", |state, _| {
            let request = |key| {
                let r = Request {
                    reason: "handoff".into(),
                    ..req(key)
                };
                Request::parse(&serde_json::to_vec(&r).unwrap()).unwrap()
            };
            let first = add(state, request("1"), 0).unwrap();
            assert_eq!(add(state, request("1"), 1).unwrap(), first);
            assert_eq!(add(state, request("2"), 89999), Err(Error::Rate("PAIR_COOLDOWN", 1)));
            Ok(())
        })
        .unwrap();
}
#[test]
fn strict_body() {
    let obj = serde_json::to_value(req("a")).unwrap();
    for key in ["source_team_id", "role", "slot_id", "hop", "turn_id", "target_slot_id"] {
        let mut v = obj.clone();
        v[key] = json!("fake");
        assert_eq!(Request::parse(&serde_json::to_vec(&v).unwrap()), Err(Error::Forbidden));
    }
    for value in [
        json!({"attachment":1}),
        json!({"reason":"bad"}),
        json!({"summary":"a\nb"}),
        json!({"target_team_id":"all"}),
    ] {
        let mut v = obj.clone();
        v.as_object_mut().unwrap().extend(value.as_object().unwrap().clone());
        assert_eq!(Request::parse(&serde_json::to_vec(&v).unwrap()), Err(Error::Invalid));
    }
    assert_eq!(Request::parse(&serde_json::to_vec(&req("a")).unwrap()), Ok(req("a")));
}
#[test]
fn persisted_dedup_and_windows() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let (v, committed) = store
        .transact("u", |s, _| {
            s.auto_outbound.insert("a".into(), 0);
            add(s, req("1"), 0)
        })
        .unwrap();
    assert_eq!(committed, Some(1));
    let store = Store::new(root.path());
    store
        .transact("u", |s, _| {
            assert_eq!(add(s, req("1"), 1)?, v);
            for changed in [
                Request {
                    target_team_id: "c".into(),
                    ..req("1")
                },
                Request {
                    summary: "changed".into(),
                    ..req("1")
                },
            ] {
                assert_eq!(add(s, changed, 1), Err(Error::Conflict("KEY_CONFLICT")));
            }
            assert_eq!(add(s, req("2"), 89999), Err(Error::Rate("PAIR_COOLDOWN", 1)));
            for i in 1..6 {
                add(s, req(&(i + 1).to_string()), 90000 * i)?;
            }
            assert_eq!(add(s, req("7"), 599999), Err(Error::Rate("TEAM_LIMIT", 1)));
            assert_eq!(
                s.accept(&seat(), req("bad"), Err(Error::Forbidden), 600000),
                Err(Error::Forbidden)
            );
            assert_eq!(s.auto_outbound["a"], 6);
            add(s, req("7"), 600000)?;
            assert_eq!(s.auto_outbound["a"], 7);
            Ok(())
        })
        .unwrap();
}

#[test]
fn corrupt_store_never_overwritten() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let file = store.file("u").unwrap();
    for data in ["{", "{\"schema\":2}"] {
        std::fs::write(&file, data).unwrap();
        assert_eq!(store.transact("u", |s, _| add(s, req("1"), 0)), Err(Error::Corrupt));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), data);
    }
}

#[tokio::test]
async fn cross_team_checks_current_seat_owner_and_dormant_readback() {
    use crate::test_utils::workspace_harness::{
        setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster, single_agent_team_request,
    };
    let (svc, repo, _, _, bus) = setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
    let events = || bus.events_by_name("team.crossTeamInboxChanged");
    let user = "user-test";
    let mut request = single_agent_team_request("source");
    let mut worker = request.agents[0].clone();
    worker.name = "worker".into();
    worker.role = "teammate".into();
    request.agents.push(worker);
    let source = svc.create_team(user, request).await.unwrap();
    let target = svc
        .create_team(user, single_agent_team_request("target"))
        .await
        .unwrap();
    let foreign = svc
        .create_team("other", single_agent_team_request("foreign"))
        .await
        .unwrap();
    svc.ensure_session(user, &source.id).await.unwrap();
    let session = svc.published_session(&source.id).unwrap();
    let seat_for = |role: &str| {
        let a = source.assistants.iter().find(|a| a.role == role).unwrap();
        session.seats().rotate(&a.slot_id, &a.conversation_id, false).unwrap()
    };
    let sender = seat_for("lead");
    let worker = seat_for("teammate");
    let notice = Request {
        target_team_id: target.id.clone(),
        ..req("1")
    };
    assert_eq!(svc.notice_snapshot(user, None).await, Err(Error::Unavailable));
    assert_eq!(
        svc.post_notice(sender.clone(), notice.clone(), || true).await,
        Err(Error::Unavailable)
    );
    let root = tempfile::tempdir().unwrap();
    svc.enable_cross_team(root.path());
    assert_eq!(
        svc.post_notice(worker.clone(), notice.clone(), || true).await,
        Err(Error::Forbidden)
    );
    assert_eq!(
        svc.post_notice(
            sender.clone(),
            Request {
                target_team_id: foreign.id,
                ..req("1")
            },
            || true
        )
        .await,
        Err(Error::Forbidden)
    );
    assert_eq!(
        svc.post_notice(sender.clone(), notice.clone(), || false).await,
        Err(Error::Forbidden)
    );
    let receipt = svc.post_notice(sender.clone(), notice.clone(), || true).await.unwrap();
    assert_eq!(receipt["status"], "queued_dormant");
    assert!(svc.published_session(&target.id).is_err());
    assert!(repo.messages_snapshot().is_empty());
    let id = receipt["notice_id"].as_str().unwrap().to_owned();
    assert_eq!(
        svc.notice_snapshot("other", Some(id.clone())).await,
        Err(Error::Forbidden)
    );
    let read = svc.notice_snapshot(user, Some(id.clone())).await.unwrap();
    assert_eq!(read["counts"][&target.id]["unread"], 0);
    assert_eq!(svc.notice_snapshot(user, Some(id)).await.unwrap(), read);
    assert_eq!(svc.notice_snapshot(user, None).await.unwrap(), read);
    let data: Vec<_> = events().into_iter().map(|e| e.data).collect();
    assert_eq!(
        data,
        vec![
            json!({"user_id":user,"revision":1}),
            json!({"user_id":user,"revision":2})
        ]
    );
    svc.set_deputy(user, &source.id, Some(&worker.slot_id)).await.unwrap();
    assert_eq!(
        svc.post_notice(worker.clone(), notice.clone(), || true).await,
        Err(Error::Conflict("KEY_CONFLICT"))
    );
    svc.set_deputy(user, &source.id, None).await.unwrap();
    assert_eq!(
        svc.post_notice(worker, notice.clone(), || true).await,
        Err(Error::Forbidden)
    );
    session.seats().revoke_and_fence(&sender.slot_id).await;
    assert_eq!(svc.post_notice(sender, notice, || true).await, Err(Error::Forbidden));
    svc.stop_session(user, &source.id).await.unwrap();
    // The source has gone offline. Opening the target must still deliver exactly once.
    svc.ensure_session(user, &target.id).await.unwrap();
    svc.inbox.get().unwrap().notify_user(user.into());
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let snap = svc.notice_snapshot(user, None).await.unwrap();
            let n = &snap["items"][0];
            assert_ne!(n["status"], "failed", "{n}");
            if n["status"] == "woken" {
                assert!(n["started_at"].is_number());
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        repo.messages_snapshot()
            .iter()
            .all(|m| !m.content.contains("[cross-team]"))
    );
    svc.stop_session(user, &target.id).await.unwrap();
}

#[tokio::test]
async fn read_terminal_notices_expire_before_counts_and_pagination_without_rewriting_schema_one() {
    use crate::test_utils::workspace_harness::{
        setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster, single_agent_team_request,
    };
    let (svc, _, _, _, bus) = setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
    let user = "user-test";
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let path = store.file(user).unwrap();
    assert!(svc.inbox.set(store).is_ok());
    let target = svc
        .create_team(user, single_agent_team_request("target"))
        .await
        .unwrap();
    // Pin the store's monotonic clock ahead of wall time for exact millisecond boundaries.
    let now = now_ms() + 86_400_000;
    let old = now - 1_800_000;
    let record = |id: &str, status: &str, read_at: Option<i64>, updated_at: i64| {
        json!({
            "notice_id":id, "source_team_id":"a", "source_slot_id":"s", "target_slot_id":"lead",
            "request":{"target_team_id":target.id,"idempotency_key":id,"reason":"urgent","summary":"help"},
            "status":status, "accepted_at":old, "updated_at":updated_at, "read_at":read_at
        })
    };
    let mut records = vec![
        record("recent-read", "woken", Some(old + 1), old),
        record("recent-update", "failed", Some(old), old + 1),
        record("unread", "woken", None, old),
        record("busy", "queued_busy", Some(old), old),
        record("reset", "queued_resetting", Some(old), old),
        record("dormant", "queued_dormant", Some(old), old),
        record("expired", "failed", Some(old), old),
    ];
    records.extend((0..200).map(|i| record(&i.to_string(), "woken", Some(old), old)));
    for (clock, failed, expected) in [
        (
            now,
            1,
            vec!["dormant", "reset", "busy", "unread", "recent-update", "recent-read"],
        ),
        (now + 1, 0, vec!["dormant", "reset", "busy", "unread"]),
    ] {
        let bytes = serde_json::to_vec_pretty(&json!({
            "schema":1,"revision":42,"last_clock_ms":clock,"auto_outbound":{},"records":records
        }))
        .unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let snapshot = svc.notice_snapshot(user, None).await.unwrap();
        assert_eq!(snapshot["revision"], 42);
        assert_eq!(
            snapshot["counts"][&target.id],
            json!({"unread":1,"pending":3,"failed":failed})
        );
        let ids: Vec<_> = snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["notice_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(bus.events_by_name("team.crossTeamInboxChanged").is_empty());
    }
    svc.finish_notice(user, "0".into(), "batch".into(), false, true)
        .await
        .unwrap();
    let snapshot = svc.notice_snapshot(user, None).await.unwrap();
    let late = snapshot["items"].as_array().unwrap().last().unwrap();
    assert_eq!(late["notice_id"], "0");
    assert_eq!(late["execution_error"], "EXECUTION_FAILED");
    assert_eq!(late["updated_at"], now + 1);
    assert_eq!(late["read_at"], old);
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (elapsed, count) in [(1_799_999, 5), (1_800_000, 4)] {
        state["last_clock_ms"] = json!(now + 1 + elapsed);
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let snapshot = svc.notice_snapshot(user, None).await.unwrap();
        assert_eq!(snapshot["items"].as_array().unwrap().len(), count);
        assert_eq!(snapshot["revision"], 43);
    }
}

#[tokio::test]
async fn runtime_read_is_target_only_idempotent_and_preserves_delivery_status() {
    use crate::test_utils::workspace_harness::{
        setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster, single_agent_team_request,
    };
    let (svc, _, _, _, bus) = setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
    let user = "user-test";
    let root = tempfile::tempdir().unwrap();
    // Keep dispatch paused so both delivery states stay fixed throughout the test.
    assert!(svc.inbox.set(Store::new(root.path())).is_ok());
    let source = svc
        .create_team(user, single_agent_team_request("source"))
        .await
        .unwrap();
    let mut request = single_agent_team_request("target");
    let mut worker = request.agents[0].clone();
    worker.name = "worker".into();
    worker.role = "teammate".into();
    request.agents.push(worker);
    let target = svc.create_team(user, request).await.unwrap();
    let foreign = svc
        .create_team("other", single_agent_team_request("foreign"))
        .await
        .unwrap();
    for (owner, team) in [(user, &source), (user, &target), ("other", &foreign)] {
        svc.ensure_session(owner, &team.id).await.unwrap();
    }
    let current = |team: &aionui_api_types::TeamResponse, role: &str| {
        let agent = team.assistants.iter().find(|a| a.role == role).unwrap();
        svc.published_session(&team.id)
            .unwrap()
            .seats()
            .rotate(&agent.slot_id, &agent.conversation_id, false)
            .unwrap()
    };
    let sender = current(&source, "lead");
    let lead = current(&target, "lead");
    let worker = current(&target, "teammate");
    let outsider = current(&foreign, "lead");
    let seed = |sender: &TeamSeatIdentity, status, key| {
        let request = Request {
            target_team_id: target.id.clone(),
            ..req(key)
        };
        let (receipt, _) = svc
            .inbox
            .get()
            .unwrap()
            .transact(user, |state, now| {
                state.accept(sender, request, Ok((lead.slot_id.clone(), status)), now)
            })
            .unwrap();
        receipt["notice_id"].as_str().unwrap().to_owned()
    };
    let queued = seed(&sender, Status::QueuedBusy, "queued");
    let read = |seat, id: &str, valid| svc.mark_notice_read_runtime(seat, id.to_owned(), move || valid);
    for caller in [sender.clone(), worker.clone(), outsider] {
        assert_eq!(read(caller, &queued, true).await, Err(Error::Forbidden));
    }
    assert_eq!(read(lead.clone(), "missing", true).await, Err(Error::Forbidden));
    assert_eq!(read(lead.clone(), &queued, false).await, Err(Error::Forbidden));
    let events = || bus.events_by_name("team.crossTeamInboxChanged");
    assert!(events().is_empty());
    let first = read(lead.clone(), &queued, true).await.unwrap();
    assert!(first["read_at"].as_i64().unwrap() > 0);
    assert_eq!(
        first,
        json!({"status":"read","persisted":true,"notice_id":queued,"target_team_id":target.id,
        "revision":2,"read_at":first["read_at"],"already_read":false})
    );
    let snapshot = svc.notice_snapshot(user, None).await.unwrap();
    assert_eq!(snapshot["items"][0]["status"], "queued_busy");
    assert_eq!(snapshot["items"][0]["updated_at"], first["read_at"]);
    let mut duplicate = first;
    duplicate["already_read"] = json!(true);
    assert_eq!(read(lead.clone(), &queued, true).await.unwrap(), duplicate);
    assert_eq!(svc.notice_snapshot(user, None).await.unwrap(), snapshot);
    assert_eq!(events().len(), 1);
    assert_eq!(events()[0].data, json!({"user_id":user,"revision":2}));

    svc.set_deputy(user, &target.id, Some(&worker.slot_id)).await.unwrap();
    svc.published_session(&target.id)
        .unwrap()
        .seats()
        .revoke_and_fence(&lead.slot_id)
        .await;
    assert_eq!(read(lead.clone(), &queued, true).await, Err(Error::Forbidden));
    assert_eq!(read(worker.clone(), &queued, true).await.unwrap(), duplicate);
    let failed = seed(&seat(), Status::Failed, "failed");
    let result = read(worker.clone(), &failed, true).await.unwrap();
    assert_eq!(result["already_read"], false);
    assert_eq!(result["revision"], 4);
    let snap = svc.notice_snapshot(user, None).await.unwrap();
    let counts = &snap["counts"][&target.id];
    assert_eq!(counts, &json!({"unread":0,"pending":1,"failed":1}));
    assert_eq!(snap["items"][1]["status"], "failed");
    assert_eq!(snap["items"][1]["read_at"], result["read_at"]);
    assert_eq!(events().len(), 2);
    assert_eq!(events()[1].data, json!({"user_id":user,"revision":4}));
    let sender = TeamSeatIdentity {
        team_id: "third".into(),
        ..seat()
    };
    let woken = seed(&sender, Status::Woken, "handled");
    let handled = read(worker.clone(), &woken, true).await.unwrap();
    assert_eq!(handled["already_read"], false);
    let before = svc.notice_snapshot(user, None).await.unwrap();
    svc.finish_notice(user, woken, "batch".into(), false, false)
        .await
        .unwrap();
    assert_eq!(svc.notice_snapshot(user, None).await.unwrap(), before);
    svc.set_deputy(user, &target.id, None).await.unwrap();
    assert_eq!(read(worker, &queued, true).await, Err(Error::Forbidden));
    assert_eq!(events().len(), 3);
    for (owner, team) in [(user, &source), (user, &target), ("other", &foreign)] {
        svc.stop_session(owner, &team.id).await.unwrap();
    }
}

#[tokio::test]
async fn only_successful_wake_turns_auto_read_and_broadcast_once() {
    check_wake(AgentTurnStatus::Completed, TurnEndCause::Completed, None).await;
    check_wake(AgentTurnStatus::Failed, TurnEndCause::Completed, None).await;
    check_wake(AgentTurnStatus::Failed, TurnEndCause::TurnStalled, None).await;
    check_wake(AgentTurnStatus::Completed, TurnEndCause::TurnStalled, None).await;
    check_wake(AgentTurnStatus::Completed, TurnEndCause::Failed, None).await;
}

#[tokio::test]
async fn cancelled_wake_stays_unread_despite_completed_status() {
    check_wake(AgentTurnStatus::Completed, TurnEndCause::UserCancelled, None).await;
}

#[tokio::test]
async fn disconnected_wake_stays_unread_despite_completed_status() {
    check_wake(AgentTurnStatus::Completed, TurnEndCause::Disconnected, None).await;
}

#[tokio::test]
async fn stopped_wake_stays_unread_despite_normal_return() {
    check_wake(
        AgentTurnStatus::Completed,
        TurnEndCause::Completed,
        Some(StopIntent::Cancel),
    )
    .await;
}

#[tokio::test]
async fn interrupted_wake_stays_unread_despite_normal_return() {
    let interrupt = StopIntent::Interrupt(BatchInterruptMetadata {
        reason: None,
        replacement_message_id: "replacement".into(),
    });
    check_wake(AgentTurnStatus::Completed, TurnEndCause::Completed, Some(interrupt)).await;
}

async fn check_wake(status: AgentTurnStatus, cause: TurnEndCause, stop: Option<StopIntent>) {
    use crate::ports::*;
    use crate::test_utils::workspace_harness::*;
    use tokio::time::{Duration, sleep, timeout};

    struct Turn {
        status: AgentTurnStatus,
        cause: TurnEndCause,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl AgentTurnExecutionPort for Turn {
        async fn run_agent_turn(
            &self,
            r: AgentTurnRequest,
        ) -> std::result::Result<AgentTurnOutcome, AgentTurnExecutionError> {
            r.on_started.unwrap()(AgentTurnStarted {
                team_run_id: r.team_run_id,
                slot_id: r.slot_id,
                role: r.role,
                conversation_id: r.conversation_id.clone(),
                turn_id: "started".into(),
            })
            .await;
            self.started.notify_one();
            self.release.notified().await;
            Ok(AgentTurnOutcome {
                end_cause: self.cause,
                conversation_id: r.conversation_id,
                turn_id: "started".into(),
                status: self.status,
                runtime: None,
                delivery_attempts: Default::default(),
                compaction_delta: 0,
            })
        }
    }
    let turn = Arc::new(Turn {
        status,
        cause,
        started: Default::default(),
        release: Default::default(),
    });
    let (_, repo, manager, convs, bus) = setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
    let svc = build_workspace_harness_service(repo, convs, bus.clone(), manager, turn.clone());
    let user = "user-test";
    let target = svc.create_team(user, single_agent_team_request("lead")).await.unwrap();
    svc.ensure_session(user, &target.id).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    svc.enable_cross_team(root.path());
    let request = Request {
        target_team_id: target.id.clone(),
        ..req("wake")
    };
    let slot = target.assistants[0].slot_id.clone();
    svc.transaction(user.into(), move |s, now| {
        s.accept(&seat(), request, Ok((slot, Status::QueuedBusy)), now)
    })
    .await
    .unwrap();
    svc.inbox.get().unwrap().notify_user(user.into());
    timeout(Duration::from_secs(6), turn.started.notified()).await.unwrap();
    let success = status == AgentTurnStatus::Completed && cause == TurnEndCause::Completed && stop.is_none();
    if let Some(intent) = stop {
        let session = svc.published_session(&target.id).unwrap();
        let work = session.work_coordinator();
        let batch = work
            .slot_snapshot(&target.assistants[0].slot_id)
            .unwrap()
            .active_batch
            .unwrap();
        assert!(work.request_stop(&batch, intent).is_some());
    }
    turn.release.notify_one();
    let events = || bus.events_by_name("team.crossTeamInboxChanged");
    // The four commits are accept, begin, started and finish.
    timeout(Duration::from_secs(6), async {
        while events().len() < 4 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing finish event for {cause:?}"));
    let snapshot = svc.notice_snapshot(user, None).await.unwrap();
    let n = &snapshot["items"][0];
    assert_eq!(n["status"], "woken");
    assert_eq!(snapshot["revision"], 4);
    assert_eq!(events()[3].data, json!({"user_id":user,"revision":4}));
    assert_eq!(snapshot["counts"][&target.id]["unread"], usize::from(!success));
    if success {
        assert!(n["read_at"].is_number());
        assert_eq!(n["read_at"], n["updated_at"]);
        assert!(n["execution_error"].is_null());
    } else {
        assert!(n["read_at"].is_null());
        assert_eq!(n["execution_error"], "EXECUTION_FAILED");
    }
    // Repeat the original outcome, then try a late success after a failure.
    let repeats: &[bool] = if success { &[false] } else { &[true, false] };
    for &failed in repeats {
        svc.finish_notice(
            user,
            n["notice_id"].as_str().unwrap().into(),
            "repeat".into(),
            false,
            failed,
        )
        .await
        .unwrap();
        assert_eq!(svc.notice_snapshot(user, None).await.unwrap(), snapshot);
        assert_eq!(events().len(), 4);
    }
    svc.stop_session(user, &target.id).await.unwrap();
}

#[test]
fn cross_team_per_direction_limit_and_key_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let mut sender = seat();
    store
        .transact("u", |s, _| {
            for i in 0..6 {
                let outbound = Request {
                    target_team_id: format!("target{i}"),
                    ..req(&i.to_string())
                };
                add(s, outbound, 100)?;
                sender.team_id = format!("sender{i}");
                s.accept(&sender, req("shared-key"), Ok(("l".into(), Status::QueuedBusy)), 100)?;
            }
            assert_eq!(add(s, req("7"), 101), Err(Error::Rate("TEAM_LIMIT", 599999)));
            sender.team_id = "another".into();
            assert_eq!(
                s.accept(&sender, req("7"), Ok(("l".into(), Status::QueuedBusy)), 101),
                Err(Error::Rate("TEAM_LIMIT", 599999))
            );
            Ok(())
        })
        .unwrap();
    let bytes = |n| serde_json::to_vec(&req(&"X".repeat(n))).unwrap();
    assert!(Request::parse(&bytes(128)).is_ok());
    assert_eq!(Request::parse(&bytes(129)), Err(Error::Invalid));
    assert_eq!(
        Request::parse(
            br#"{"target_team_id":"a","target_team_id":"b","reason":"urgent","summary":"s","idempotency_key":"k"}"#
        ),
        Err(Error::Invalid)
    );
}

#[tokio::test]
async fn cross_team_reset_gate_and_failed_lock_write_prevent_turn_until_safe() {
    use crate::ports::*;
    use crate::test_utils::workspace_harness::*;
    use crate::work_coordinator::{CausalBinding, ContextResetGate, EnqueueRequest, RuntimeConstraint};
    use crate::work_source::WorkSource;
    use std::{sync::atomic::Ordering, time::Duration};
    use tokio::time::{sleep, timeout};
    struct Probe(tokio::sync::mpsc::UnboundedSender<String>);
    #[async_trait::async_trait]
    impl AgentTurnExecutionPort for Probe {
        async fn run_agent_turn(
            &self,
            r: AgentTurnRequest,
        ) -> std::result::Result<AgentTurnOutcome, AgentTurnExecutionError> {
            self.0.send(r.content).unwrap();
            r.on_started.unwrap()(AgentTurnStarted {
                team_run_id: r.team_run_id,
                slot_id: r.slot_id,
                role: r.role,
                conversation_id: r.conversation_id,
                turn_id: "opened".into(),
            })
            .await;
            Err(AgentTurnExecutionError::Failed {
                reason: "after start".into(),
            })
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, repo, manager, convs) = setup_with_factory_metadata_team_repo_and_conversation_repo();
    let bus = Arc::new(RecordingBroadcaster::new());
    let svc = build_workspace_harness_service(repo, convs, bus.clone(), manager, Arc::new(Probe(tx)));
    let user = "user-test";
    let target = svc.create_team(user, single_agent_team_request("lead")).await.unwrap();
    let a = &target.assistants[0];
    let slot = &a.slot_id;
    svc.ensure_session(user, &target.id).await.unwrap();
    let session = svc.published_session(&target.id).unwrap();
    let co = session.work_coordinator();
    // A target can become unavailable between reservation and commit.
    let lease = co
        .acquire_enqueue(EnqueueRequest {
            slot_id: slot.clone(),
            role: aionui_api_types::TeamRunTargetRole::Lead,
            source: WorkSource::CrossTeam,
            binding: CausalBinding::SystemInitiated { inherit_from: None },
        })
        .unwrap();
    co.set_runtime_constraint(
        slot,
        RuntimeConstraint::Failed {
            operation_id: 99,
            classification: "attach_failed",
        },
    );
    assert!(co.commit_cross_team(&lease, "rejected".into()).is_err());
    co.abort_enqueue(&lease, "cross_team_busy");
    co.set_runtime_constraint(slot, RuntimeConstraint::Ready);
    assert!(!co.context_reset_busy(slot));
    assert!(co.snapshot().active_run_summary.is_none());
    assert!(session.team_run_manager().current_active_run_id().is_none());

    co.begin_context_reset(
        slot,
        aionui_api_types::TeamRunTargetRole::Lead,
        &ContextResetGate {
            resume_paused: false,
            request_id: "reset".into(),
            handoff: None,
            _anchor_pin: None,
        },
        false,
    )
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    svc.enable_cross_team(root.path());
    let store = svc.inbox.get().unwrap();
    store.fail_dispatch.store(true, Ordering::SeqCst);
    let request = Request {
        target_team_id: target.id.clone(),
        ..req("test")
    };
    let bound = slot.clone();
    svc.transaction(user.into(), move |s, now| {
        s.accept(&seat(), request, Ok((bound, Status::QueuedBusy)), now)
    })
    .await
    .unwrap();
    store.notify_user(user.into());
    timeout(Duration::from_secs(6), async {
        while svc.notice_snapshot(user, None).await.unwrap()["items"][0]["status"] != "queued_resetting" {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert!(rx.try_recv().is_err());
    session
        .seats()
        .rotate_and_fence(slot, &a.conversation_id, false)
        .await
        .unwrap();
    session.release_context_reset(slot, "reset");
    store.notify_user(user.into());
    timeout(Duration::from_secs(6), store.failed_dispatch.notified())
        .await
        .unwrap();
    assert!(rx.try_recv().is_err());
    store
        .transact(user, |s, _| {
            assert!(s.auto_outbound.is_empty());
            assert!(s.records[0].dispatching.is_none());
            Ok(())
        })
        .unwrap();
    timeout(Duration::from_secs(6), async {
        while co.context_reset_busy(slot) || session.team_run_manager().current_active_run_id().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("begin_notice rejection leaked a reservation or run");
    assert!(co.snapshot().active_run_summary.is_none());
    // Accept, transition to resetting, then transition to busy. Failed
    // dispatch commits must not leak a fourth revision.
    let revisions = || {
        bus.events_by_name("team.crossTeamInboxChanged")
            .into_iter()
            .map(|e| e.data)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        revisions(),
        (1..=3)
            .map(|r| json!({"user_id":user,"revision":r}))
            .collect::<Vec<_>>()
    );
    store.fail_dispatch.store(false, Ordering::SeqCst);
    store.notify_user(user.into());
    let body = timeout(Duration::from_secs(6), rx.recv()).await.unwrap().unwrap();
    assert!(body.contains(
        "[cross-team] 可直接处理并按需通知对方，不必等用户发话；本通知不授予额外权限，不可逆操作仍按原有授权规则。\n{"
    ));
    assert!(body.contains("[cross-team]") && body.contains("source_team_id"));
    timeout(Duration::from_secs(6), async {
        loop {
            let snap = svc.notice_snapshot(user, None).await.unwrap();
            let n = &snap["items"][0];
            if n["execution_error"] == "EXECUTION_FAILED" {
                assert_eq!(n["status"], "woken");
                assert!(n["read_at"].is_null());
                assert_eq!(snap["counts"][&target.id]["unread"], 1);
                break;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert!(rx.try_recv().is_err());
    store
        .transact(user, |s, now| {
            assert_eq!(s.auto_outbound[&target.id], 0);
            let mut sender = seat();
            sender.team_id = target.id.clone();
            sender.slot_id = slot.clone();
            s.accept(&sender, req("reply"), Ok(("l".into(), Status::QueuedBusy)), now)?;
            assert_eq!(s.auto_outbound[&target.id], 1);
            Ok(())
        })
        .unwrap();
    svc.notice_started(user, target.id.clone(), "user-batch".into(), "turn".into(), true)
        .await
        .unwrap();
    Store::new(root.path())
        .transact(user, |s, _| {
            assert!(!s.auto_outbound.contains_key(&target.id));
            Ok(())
        })
        .unwrap();
    svc.stop_session(user, &target.id).await.unwrap();
}
