use super::*;
use crate::{
    member_runtime::MemberRuntimeSnapshot,
    session::TeamSession,
    work_coordinator::{CausalBinding, EnqueueRequest},
    work_source::WorkSource,
};
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Dispatch {
    boot: String,
    batch_id: String,
    created_counter: bool,
}

impl Notice {
    fn fail(&mut self, code: &str, now: i64) {
        self.status = Status::Failed;
        self.error_code = Some(code.into());
        self.updated_at = now;
        self.dispatching = None;
    }
}
impl store::State {
    pub(super) fn recover(&mut self, boot: &str, now: i64) {
        for n in &mut self.records {
            if n.dispatching.as_ref().is_some_and(|d| d.boot != boot) {
                n.fail("DISPATCH_UNKNOWN", now);
                self.revision += 1;
            }
        }
    }
    fn begin(&mut self, team: &str, id: &str, batch_id: String, boot: String, now: i64) -> Result<()> {
        let n = self
            .records
            .iter_mut()
            .find(|n| n.request.target_team_id == team && !n.status.terminal())
            .ok_or(Error::Forbidden)?;
        if n.notice_id != id || n.dispatching.is_some() {
            return Err(Error::Forbidden);
        }
        let created_counter =
            if let std::collections::btree_map::Entry::Vacant(entry) = self.auto_outbound.entry(team.into()) {
                entry.insert(0);
                true
            } else {
                false
            };
        n.dispatching = Some(Dispatch {
            boot,
            batch_id,
            created_counter,
        });
        n.updated_at = now;
        self.changed();
        Ok(())
    }
    fn started(&mut self, batch: &str, turn: String, now: i64) -> Result<()> {
        let n = self
            .records
            .iter_mut()
            .find(|n| n.dispatching.as_ref().is_some_and(|d| d.batch_id == batch))
            .ok_or(Error::Forbidden)?;
        n.status = Status::Woken;
        n.dispatching = None;
        n.turn_id = Some(turn);
        n.started_at = Some(now);
        n.updated_at = now;
        self.changed();
        Ok(())
    }
    fn finish(&mut self, id: &str, batch: &str, retry: bool, failed: bool, now: i64) -> Result<()> {
        let n = self
            .records
            .iter_mut()
            .find(|n| n.notice_id == id)
            .ok_or(Error::Forbidden)?;
        if let Some(d) = n.dispatching.as_ref().filter(|d| d.batch_id == batch) {
            if retry {
                if d.created_counter {
                    self.auto_outbound.remove(&n.request.target_team_id);
                }
                n.dispatching = None;
            } else {
                n.fail("DISPATCH_UNKNOWN", now)
            }
        } else if n.status == Status::Woken && failed && n.execution_error.is_none() {
            n.execution_error = Some("EXECUTION_FAILED".into());
        } else if n.status == Status::Woken && !failed && n.execution_error.is_none() && n.read_at.is_none() {
            n.read_at = Some(now);
        } else {
            return Ok(());
        }
        n.updated_at = now;
        self.changed();
        Ok(())
    }
}
impl Store {
    pub(super) fn notify_user(&self, user: String) {
        self.users.insert(user);
        self.signal.notify_one();
    }
}

#[derive(PartialEq)]
enum Stage {
    Accept,
    Schedule,
    Dispatch,
}
enum Target {
    Failed(&'static str),
    Queued(Status),
    Ready(Arc<TeamSession>),
}
impl TeamSessionService {
    pub(super) fn start_dispatcher(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let signal = self.inbox.get().unwrap().signal.clone();
        tokio::spawn(async move {
            let mut restored = false;
            loop {
                let Some(svc) = weak.upgrade() else { break };
                let store = svc.inbox.get().unwrap();
                if !restored && let Ok(rows) = svc.repo.list_teams_for_restore().await {
                    for row in rows {
                        store.users.insert(row.user_id);
                    }
                    restored = true;
                }
                let users = store.users.iter().map(|u| u.key().clone()).collect::<Vec<_>>();
                for user in users {
                    // Remove before scanning. A concurrent acceptance always re-arms the scan.
                    store.users.remove(&user);
                    match svc.scan(&user).await {
                        Ok(false) => {}
                        Ok(true) => {
                            store.users.insert(user);
                        }
                        Err(e) => {
                            tracing::warn!(?e, "cross-team dispatch unavailable");
                            store.users.insert(user);
                        }
                    }
                }
                drop(svc);
                tokio::select! {_=signal.notified()=>{},_=tokio::time::sleep(Duration::from_secs(2))=>{}}
            }
        });
    }
    pub(super) async fn initial_status(&self, user: &str, team: &str, slot: &str) -> Result<Status> {
        match self.target(user, team, slot, Stage::Accept).await? {
            Target::Failed("LEAD_CHANGED") => Err(Error::Conflict("LEAD_NOT_UNIQUE")),
            Target::Failed("REVOKED" | "TARGET_GONE") => Err(Error::Forbidden),
            Target::Queued(status) => Ok(status),
            _ => Ok(Status::QueuedBusy),
        }
    }
    async fn target(&self, user: &str, team: &str, slot: &str, stage: Stage) -> Result<Target> {
        let Some(row) = self.repo.get_team(user, team).await.map_err(|_| Error::Unavailable)? else {
            return Ok(Target::Failed("TARGET_GONE"));
        };
        if row.user_id != user || row.id != team {
            return Ok(Target::Failed("REVOKED"));
        }
        let roster: Vec<TeamAgent> = serde_json::from_str(&row.agents).unwrap_or_default();
        let Ok(agent) = lead(&roster) else {
            return Ok(Target::Failed("LEAD_CHANGED"));
        };
        if agent.slot_id != slot {
            return Ok(Target::Failed("LEAD_CHANGED"));
        }
        let dormant = Target::Queued(Status::QueuedDormant);
        let Ok(session) = self.published_session(team) else {
            return Ok(dormant);
        };
        if session.user_id() != user {
            return Ok(Target::Failed("REVOKED"));
        }
        let live = session.scheduler().list_agents().await;
        let Ok(current) = lead(&live) else {
            return Ok(Target::Failed("LEAD_CHANGED"));
        };
        if current.slot_id != slot {
            return Ok(Target::Failed("LEAD_CHANGED"));
        }
        let co = session.work_coordinator();
        if co.cross_team_paused(slot)
            || !self
                .repo
                .list_teams_by_user(user)
                .await
                .map_err(|_| Error::Unavailable)?
                .iter()
                .any(|r| r.id == team)
        {
            return Ok(dormant);
        }
        if session.is_auto_reset_claiming(slot)
            || co.context_reset_gate(slot).is_some()
            || agent.context_governance.awaiting_context_reset
            || current.context_governance.awaiting_context_reset
            || current.conversation_id != agent.conversation_id
            || self.pending_confirmation_count(&current.conversation_id) > 0
        {
            return Ok(Target::Queued(Status::QueuedResetting));
        }
        let busy = Target::Queued(Status::QueuedBusy);
        if stage != Stage::Dispatch
            && (co.context_reset_busy(slot)
                || !session
                    .scheduler()
                    .get_status(slot)
                    .await
                    .is_ok_and(crate::scheduler::is_settled))
        {
            return Ok(busy);
        }
        match session.member_runtimes().snapshot(slot) {
            MemberRuntimeSnapshot::Failed { .. } => return Ok(Target::Failed("ATTACH_FAILED")),
            MemberRuntimeSnapshot::Attaching { .. } => return Ok(busy),
            MemberRuntimeSnapshot::Removing { .. } | MemberRuntimeSnapshot::SessionStopped => return Ok(dormant),
            MemberRuntimeSnapshot::Absent if !session.event_loops().has(slot) => {
                if stage == Stage::Schedule && session.ensure_member_runtime_lazy(slot, false).await.is_err() {
                    return Ok(Target::Failed("ATTACH_FAILED"));
                }
                return Ok(busy);
            }
            _ => {}
        }
        Ok(Target::Ready(session))
    }
    async fn scan(self: &Arc<Self>, user: &str) -> Result<bool> {
        let pending = self
            .transaction(user.into(), |s, _| {
                let mut seen = HashSet::new();
                Ok(s.records
                    .iter()
                    .filter(|n| !n.status.terminal() && seen.insert(&n.request.target_team_id))
                    .cloned()
                    .collect::<Vec<_>>())
            })
            .await?;
        for n in &pending {
            if n.dispatching.is_some() {
                continue;
            }
            let team = &n.request.target_team_id;
            let slot = &n.target_slot_id;
            let lock = self.add_agent_locks.entry(team.clone()).or_default().clone();
            let Ok(_guard) = lock.try_lock() else { continue };
            let target = self.target(user, team, slot, Stage::Schedule).await?;
            let (status, error) = match &target {
                Target::Queued(s) => (*s, None),
                Target::Failed(code) => (Status::Failed, Some(*code)),
                Target::Ready(_) => (Status::QueuedBusy, None),
            };
            let id = n.notice_id.clone();
            if n.status != status {
                self.transaction(user.into(), move |s, now| {
                    if let Some(item) = s
                        .records
                        .iter_mut()
                        .find(|i| i.notice_id == id && !i.status.terminal() && i.dispatching.is_none())
                    {
                        item.status = status;
                        item.updated_at = now;
                        item.error_code = error.map(String::from);
                        s.changed();
                    }
                    Ok(())
                })
                .await?;
            }
            if let Target::Ready(session) = target {
                if session.publish_runtime_constraint(slot).await.is_err()
                    || self.capture_published_session(&session).is_none()
                {
                    continue;
                }
                let co = session.work_coordinator();
                if let Ok(lease) = co.acquire_enqueue(EnqueueRequest {
                    slot_id: slot.clone(),
                    role: aionui_api_types::TeamRunTargetRole::Lead,
                    source: WorkSource::CrossTeam,
                    binding: CausalBinding::SystemInitiated { inherit_from: None },
                }) {
                    if co.commit_cross_team(&lease, n.notice_id.clone()).is_err() {
                        co.abort_enqueue(&lease, "cross_team_busy");
                    } else {
                        session.event_loops().notify(slot);
                    }
                }
            }
        }
        Ok(!pending.is_empty())
    }
}

impl TeamSessionService {
    pub(crate) async fn notice_body(self: &Arc<Self>, session: &TeamSession, slot: &str, id: &str) -> Result<String> {
        let team = session.team_id().to_owned();
        let slot = slot.to_owned();
        let id = id.to_owned();
        self.transaction(session.user_id().into(), move |s, _| {
            let n = s
                .records
                .iter()
                .find(|n| {
                    n.notice_id == id
                        && n.request.target_team_id == team
                        && n.target_slot_id == slot
                        && !n.status.terminal()
                        && n.dispatching.is_none()
                })
                .ok_or(Error::Forbidden)?;
            Ok(format!("[cross-team] 可直接处理并按需通知对方，不必等用户发话；本通知不授予额外权限，不可逆操作仍按原有授权规则。\n{}", n.payload()))
        })
        .await
    }

    pub(crate) async fn review_blocked(self: &Arc<Self>, user: &str, id: String) -> Result<()> {
        self.transaction(user.into(), move |s, now| {
            if let Some(n) = s
                .records
                .iter_mut()
                .find(|n| n.notice_id == id && !n.status.terminal() && n.dispatching.is_none())
            {
                n.fail("REVIEW_BLOCKED", now);
                s.changed();
            }
            Ok(())
        })
        .await
    }
    pub(crate) async fn begin_notice(
        self: &Arc<Self>,
        session: &TeamSession,
        slot: &str,
        id: String,
        batch: String,
        conversation: &str,
    ) -> Result<()> {
        let user = session.user_id();
        let team = session.team_id().to_owned();
        let lock = self.add_agent_locks.entry(team.clone()).or_default().clone();
        let guard = lock.lock_owned().await;
        let Target::Ready(current) = self.target(user, &team, slot, Stage::Dispatch).await? else {
            return Err(Error::Forbidden);
        };
        if !std::ptr::eq(session, current.as_ref())
            || current
                .scheduler()
                .get_agent(slot)
                .await
                .map_err(|_| Error::Forbidden)?
                .conversation_id
                != conversation
        {
            return Err(Error::Forbidden);
        }
        let boot = self.inbox.get().ok_or(Error::Unavailable)?.boot.clone();
        self.transaction(user.into(), move |state, now| {
            state.begin(&team, &id, batch, boot, now)?;
            Ok(guard)
        })
        .await
        .map(drop)
    }
    pub(crate) async fn notice_started(
        self: &Arc<Self>,
        user: &str,
        team: String,
        batch: String,
        turn: String,
        unlock: bool,
    ) -> Result<()> {
        if self.inbox.get().is_none() {
            return Ok(());
        }
        self.transaction(user.into(), move |s, now| {
            if unlock {
                if s.auto_outbound.remove(&team).is_some() {
                    s.changed()
                }
                Ok(())
            } else {
                s.started(&batch, turn, now)
            }
        })
        .await
    }
    pub(crate) async fn finish_notice(
        self: &Arc<Self>,
        user: &str,
        id: String,
        batch: String,
        retry: bool,
        failed: bool,
    ) -> Result<()> {
        self.transaction(user.into(), move |s, now| s.finish(&id, &batch, retry, failed, now))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cross_team_ten_consecutive_replies_stay_capped_until_user_turn_starts() {
        use super::super::tests::{req, seat};
        use crate::test_utils::workspace_harness::{
            setup_with_factory_metadata_team_repo_and_conversation_repo, single_agent_team_request,
        };

        let (svc, _, _, _) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let user = "user-test";
        let team = svc.create_team(user, single_agent_team_request("lead")).await.unwrap();
        let lead = &team.assistants[0];
        let sender = TeamSeatIdentity {
            team_id: team.id.clone(),
            slot_id: lead.slot_id.clone(),
            user_id: user.into(),
            ..seat()
        };
        let reply = |key: &str| Request {
            target_team_id: "a".into(),
            ..req(key)
        };
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        store
            .transact(user, |s, now| {
                // A wakes the lead once. Reply immediately, then space sends to clear both rate limits.
                let start = now - 1_000_000;
                let wake = Request {
                    target_team_id: team.id.clone(),
                    ..req("wake")
                };
                let receipt = s.accept(&seat(), wake, Ok((lead.slot_id.clone(), Status::QueuedBusy)), start)?;
                s.begin(
                    &team.id,
                    receipt["notice_id"].as_str().unwrap(),
                    "batch".into(),
                    store.boot.clone(),
                    start,
                )?;
                s.started("batch", "turn".into(), start)?;
                for i in 1..=10 {
                    let at = start + (i - 1) * 100_000;
                    s.accept(
                        &sender,
                        reply(&i.to_string()),
                        Ok(("lead".into(), Status::QueuedBusy)),
                        at,
                    )?;
                    assert_eq!(s.auto_outbound[&team.id], i as u32);
                }
                Ok(())
            })
            .unwrap();
        drop(store);

        // Reopen without a dispatcher so only the user's business turn can change the quota.
        assert!(svc.inbox.set(Store::new(root.path())).is_ok());
        let store = svc.inbox.get().unwrap();
        let eleventh =
            |s: &mut store::State, now| s.accept(&sender, reply("11"), Ok(("lead".into(), Status::QueuedBusy)), now);
        store
            .transact(user, |s, now| {
                assert_eq!(s.auto_outbound[&team.id], 10);
                assert_eq!(eleventh(s, now), Err(Error::Hop));
                Ok(())
            })
            .unwrap();
        svc.send_message(user, &team.id, "continue", None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            while store
                .transact(user, |s, _| Ok(s.auto_outbound.contains_key(&team.id)))
                .unwrap()
                .0
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("accepted lead user turn must clear the persisted outbound quota");
        store.transact(user, eleventh).unwrap();
        svc.stop_session(user, &team.id).await.unwrap();
    }

    #[test]
    fn cross_team_repeated_wakes_share_ten_sends_across_roles_and_restarts() {
        let root = tempfile::tempdir().unwrap();
        let base = now_ms();
        // A's initial notification precedes its first wake. B replies immediately.
        for step in 0..=20 {
            let store = Store::new(root.path());
            store
                .transact("u", |s, _| {
                    let mut sender = super::super::tests::seat();
                    let mut req = super::super::tests::req(&step.to_string());
                    if step % 2 == 1 {
                        sender.team_id = "b".into();
                        req.target_team_id = "a".into();
                    }
                    sender.slot_id = if step % 4 < 2 { "lead" } else { "deputy" }.into();
                    let time = base + (step / 2) * 100_000;
                    let team = req.target_team_id.clone();
                    let dest = || Ok(("lead".into(), Status::QueuedBusy));
                    let receipt = s.accept(&sender, req.clone(), dest(), time)?;
                    assert_eq!(s.accept(&sender, req, dest(), time)?, receipt);
                    s.begin(
                        &team,
                        receipt["notice_id"].as_str().unwrap(),
                        "batch".into(),
                        store.boot.clone(),
                        time,
                    )?;
                    s.started("batch", "turn".into(), time)
                })
                .unwrap();
        }
        Store::new(root.path())
            .transact("u", |s, _| {
                for (source, target) in [("a", "b"), ("b", "a")] {
                    let mut sender = super::super::tests::seat();
                    sender.team_id = source.into();
                    let mut req = super::super::tests::req("eleventh");
                    req.target_team_id = target.into();
                    assert_eq!(
                        s.accept(&sender, req, Ok(("lead".into(), Status::QueuedBusy)), base + 2_000_000),
                        Err(Error::Hop)
                    );
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn cross_team_dispatch_crash_and_counter_rollback() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let sender = super::super::tests::seat();
        let (id, _) = store
            .transact("u", |s, now| {
                let receipt = s.accept(
                    &sender,
                    super::super::tests::req("1"),
                    Ok(("lead".into(), Status::QueuedBusy)),
                    now,
                )?;
                Ok(receipt["notice_id"].as_str().unwrap().to_owned())
            })
            .unwrap();
        store
            .transact("u", |s, now| {
                for prior in [None, Some(6)] {
                    if let Some(count) = prior {
                        s.auto_outbound.insert("b".into(), count);
                    }
                    s.begin("b", &id, "retry".into(), store.boot.clone(), now)?;
                    assert_eq!(s.auto_outbound["b"], prior.unwrap_or(0));
                    s.finish(&id, "retry", true, true, now)?;
                    assert_eq!(s.auto_outbound.get("b").copied(), prior);
                }
                s.begin("b", &id, "unknown".into(), store.boot.clone(), now)
            })
            .unwrap();
        let restarted = Store::new(root.path());
        restarted
            .transact("u", |s, now| {
                let n = &s.records[0];
                assert_eq!(n.status, Status::Failed);
                assert_eq!(n.error_code.as_deref(), Some("DISPATCH_UNKNOWN"));
                assert!(s.begin("b", &id, "again".into(), restarted.boot.clone(), now).is_err());
                assert_eq!(s.auto_outbound["b"], 6);
                let mut reply = sender.clone();
                reply.team_id = "b".into();
                reply.slot_id = "deputy".into();
                for i in 0..4 {
                    let req = Request {
                        target_team_id: "a".into(),
                        ..super::super::tests::req(&format!("reply-{i}"))
                    };
                    s.accept(&reply, req, Ok(("lead".into(), Status::QueuedBusy)), now + i * 90_000)?;
                }
                assert_eq!(s.auto_outbound["b"], 10);
                for slot in ["deputy", "lead"] {
                    let mut from = sender.clone();
                    from.team_id = "b".into();
                    from.slot_id = slot.into();
                    for team in ["a", "third"] {
                        let req = Request {
                            target_team_id: team.into(),
                            ..super::super::tests::req("new")
                        };
                        assert_eq!(
                            s.accept(&from, req, Ok(("lead".into(), Status::QueuedBusy)), now + 600_000),
                            Err(Error::Hop)
                        );
                    }
                }
                Ok(())
            })
            .unwrap();
    }
}
