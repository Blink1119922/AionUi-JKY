//! Same-owner notices deliberately bypass the ordinary team mailbox.
mod dispatch;
mod store;
#[cfg(test)]
mod tests;
use super::{Arc, TeamAgent, TeamSessionService, TeammateRole, generate_id, now_ms};
use crate::events::TEAM_CROSS_TEAM_INBOX_CHANGED_EVENT;
use aionui_ai_agent::team_seat::TeamSeatIdentity;
use aionui_api_types::WebSocketMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
pub(crate) use store::Store;

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, PartialEq)]
pub enum Error {
    Forbidden,
    Invalid,
    Large,
    Conflict(&'static str),
    Rate(&'static str, i64),
    Hop,
    Unavailable,
    Corrupt,
    Unknown,
    Auth,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub struct Request {
    target_team_id: String,
    idempotency_key: String,
    reason: String,
    summary: String,
    resource: Option<String>,
    coord_msg_id: Option<String>,
}
impl Request {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let obj: Value = serde_json::from_slice(data).map_err(|_| Error::Invalid)?;
        for key in obj.as_object().ok_or(Error::Invalid)?.keys() {
            let name = key.to_ascii_lowercase().replace(['-', '_'], "");
            if [
                "agent",
                "source",
                "sender",
                "caller",
                "from",
                "role",
                "slot",
                "hop",
                "turn",
                "batch",
                "user",
                "seat",
                "credential",
                "conversation",
                "session",
                "team",
                "lead",
                "deputy",
                "origin",
                "targetuser",
                "targetslot",
                "targetlead",
                "targetagent",
                "targetseat",
                "targetconversation",
                "targetrole",
                "root",
                "notice",
                "outbound",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            {
                return Err(Error::Forbidden);
            }
        }
        let v: Self = serde_json::from_slice(data).map_err(|_| Error::Invalid)?;
        for id in [&v.target_team_id, &v.idempotency_key] {
            if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(Error::Invalid);
            }
        }
        if v.target_team_id.eq_ignore_ascii_case("all")
            || !matches!(v.reason.as_str(), "exception" | "urgent" | "handoff")
        {
            return Err(Error::Invalid);
        }
        for (field, max) in [
            (Some(&v.summary), 2048),
            (v.resource.as_ref(), 256),
            (v.coord_msg_id.as_ref(), 64),
        ] {
            if let Some(x) = field {
                if x.len() > max {
                    return Err(Error::Large);
                }
                if x.trim().is_empty() || x.chars().any(char::is_control) {
                    return Err(Error::Invalid);
                }
            }
        }
        Ok(v)
    }
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Status {
    QueuedBusy,
    QueuedDormant,
    QueuedResetting,
    Woken,
    Failed,
}
impl Status {
    fn terminal(self) -> bool {
        matches!(self, Self::Woken | Self::Failed)
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Notice {
    notice_id: String,
    source_team_id: String,
    source_slot_id: String,
    target_slot_id: String,
    request: Request,
    status: Status,
    accepted_at: i64,
    updated_at: i64,
    started_at: Option<i64>,
    read_at: Option<i64>,
    error_code: Option<String>,
    execution_error: Option<String>,
    turn_id: Option<String>,
    dispatching: Option<dispatch::Dispatch>,
}
impl Notice {
    fn hidden_from_inbox(&self, now: i64) -> bool {
        const READ_DISPLAY_MS: i64 = 30 * 60 * 1000;
        self.status.terminal()
            && self
                .read_at
                .is_some_and(|read| now.saturating_sub(self.updated_at.max(read)) >= READ_DISPLAY_MS)
    }

    fn receipt(&self, revision: u64) -> Value {
        json!({
            "notice_id": self.notice_id, "target_team_id": self.request.target_team_id,
            "status": self.status, "persisted": true, "revision": revision,
            "accepted_at": self.accepted_at, "updated_at": self.updated_at,
            "started_at": self.started_at, "read_at": self.read_at,
            "error_code": self.error_code, "execution_error": self.execution_error
        })
    }

    fn payload(&self) -> Value {
        json!({
            "notice_id": self.notice_id, "source_team_id": self.source_team_id,
            "source_slot_id": self.source_slot_id, "reason": self.request.reason,
            "summary": self.request.summary, "resource": self.request.resource,
            "coord_msg_id": self.request.coord_msg_id
        })
    }

    fn item(&self, revision: u64) -> Value {
        let mut item = self.receipt(revision);
        item["target_slot_id"] = json!(self.target_slot_id);
        if let Value::Object(payload) = self.payload() {
            item.as_object_mut().unwrap().extend(payload);
        }
        item
    }
}
fn lead(agents: &[TeamAgent]) -> Result<&TeamAgent> {
    let mut leads = agents.iter().filter(|a| a.role == TeammateRole::Lead);
    leads
        .next()
        .filter(|a| {
            !a.slot_id.is_empty()
                && leads.next().is_none()
                && agents.iter().filter(|x| x.slot_id == a.slot_id).count() == 1
        })
        .ok_or(Error::Conflict("LEAD_NOT_UNIQUE"))
}
fn allowed(agents: &[TeamAgent], seat: &TeamSeatIdentity) -> bool {
    let Ok(l) = lead(agents) else { return false };
    let mut members = agents.iter().filter(|a| a.slot_id == seat.slot_id);
    members.next().is_some_and(|a| {
        members.next().is_none()
            && a.conversation_id == seat.conversation_id
            && (a.slot_id == l.slot_id || (a.deputy && agents.iter().filter(|x| x.deputy).count() == 1))
    })
}
struct RuntimeCommit {
    session: Arc<crate::session::TeamSession>,
    _membership: tokio::sync::OwnedMutexGuard<()>,
    _commit: tokio::sync::OwnedMutexGuard<()>,
}

impl TeamSessionService {
    pub fn enable_cross_team(self: &Arc<Self>, root: &std::path::Path) {
        if self.inbox.set(Store::new(root)).is_ok() {
            self.start_dispatcher();
        }
    }
    async fn transaction<T: Send + 'static>(
        self: &Arc<Self>,
        user: String,
        op: impl FnOnce(&mut store::State, i64) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let service = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            let (out, committed) = service.inbox.get().ok_or(Error::Unavailable)?.transact(&user, op)?;
            // The writer lock is released. Notify even if the caller stopped waiting.
            if let Some(revision) = committed {
                service.broadcaster.broadcast(WebSocketMessage::new(
                    TEAM_CROSS_TEAM_INBOX_CHANGED_EVENT,
                    json!({"user_id": user, "revision": revision}),
                ));
            }
            Ok(out)
        })
        .await
        .map_err(|_| Error::Unknown)?;
        if matches!(result, Err(Error::Corrupt | Error::Unavailable)) {
            tracing::warn!("cross-team inbox unavailable: {:?}", result.as_ref().err());
        }
        result
    }
    async fn roster(&self, user: &str, team: &str) -> Result<Vec<TeamAgent>> {
        let row = self
            .repo
            .get_team(user, team)
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Forbidden)?;
        if row.user_id != user || row.id != team {
            return Err(Error::Forbidden);
        }
        serde_json::from_str(&row.agents).map_err(|_| Error::Conflict("LEAD_NOT_UNIQUE"))
    }
    async fn verify_team_authority(&self, seat: &TeamSeatIdentity) -> Result<()> {
        self.resolve_team_tool_context(&seat.user_id, &seat.conversation_id, Some(seat.clone()))
            .await
            .map_err(|_| Error::Forbidden)?
            .context
            .ok_or(Error::Forbidden)?;
        let session = self.published_session(&seat.team_id).map_err(|_| Error::Forbidden)?;
        if !self
            .repo
            .list_teams_by_user(&seat.user_id)
            .await
            .map_err(|_| Error::Unavailable)?
            .iter()
            .any(|row| row.id == seat.team_id && row.user_id == seat.user_id)
        {
            return Err(Error::Forbidden);
        }
        if !allowed(&self.roster(&seat.user_id, &seat.team_id).await?, seat)
            || !allowed(&session.scheduler().list_agents().await, seat)
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
    async fn begin_runtime_commit(&self, seat: &TeamSeatIdentity) -> Result<RuntimeCommit> {
        self.verify_team_authority(seat).await?;
        let lock = self.add_agent_locks.entry(seat.team_id.clone()).or_default().clone();
        let session = self.published_session(&seat.team_id).map_err(|_| Error::Forbidden)?;
        let commit = session.seats().begin_commit(seat).await.ok_or(Error::Forbidden)?;
        let revoked = session.seats().cancellation_token(seat);
        let membership = tokio::select! {
            _ = revoked.cancelled() => return Err(Error::Forbidden),
            guard = lock.lock_owned() => guard,
        };
        Ok(RuntimeCommit {
            session,
            _membership: membership,
            _commit: commit,
        })
    }
    async fn commit_runtime(
        self: &Arc<Self>,
        guard: RuntimeCommit,
        seat: TeamSeatIdentity,
        validate: impl FnOnce() -> bool + Send + 'static,
        op: impl FnOnce(&mut store::State, &TeamSeatIdentity, i64) -> Result<Value> + Send + 'static,
    ) -> Result<Value> {
        self.verify_team_authority(&seat).await?;
        self.transaction(seat.user_id.clone(), move |state, now| {
            if !validate() || !guard.session.seats().is_current(&seat) {
                return Err(Error::Forbidden);
            }
            // Carry both guards through atomic persistence, even on caller cancellation.
            Ok((op(state, &seat, now)?, guard))
        })
        .await
        .map(|(value, _)| value)
    }
    pub async fn post_notice(
        self: &Arc<Self>,
        seat: TeamSeatIdentity,
        req: Request,
        validate: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<Value> {
        if self.inbox.get().is_none() {
            return Err(Error::Unavailable);
        }
        if seat.team_id == req.target_team_id {
            return Err(Error::Forbidden);
        }
        let guard = self.begin_runtime_commit(&seat).await?;
        let target = &req.target_team_id;
        let destination = async {
            let slot = lead(&self.roster(&seat.user_id, target).await?)?.slot_id.clone();
            let status = self.initial_status(&seat.user_id, target, &slot).await?;
            Ok((slot, status))
        }
        .await;
        let user = seat.user_id.clone();
        let result = self
            .commit_runtime(guard, seat, validate, move |state, seat, now| {
                state.accept(seat, req, destination, now)
            })
            .await?;
        if let Some(store) = self.inbox.get() {
            store.notify_user(user);
        }
        Ok(result)
    }
    pub async fn mark_notice_read_runtime(
        self: &Arc<Self>,
        seat: TeamSeatIdentity,
        notice_id: String,
        validate: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<Value> {
        if self.inbox.get().is_none() {
            return Err(Error::Unavailable);
        }
        let guard = self.begin_runtime_commit(&seat).await?;
        self.commit_runtime(guard, seat, validate, move |state, seat, now| {
            let (read_at, already_read) = state.mark_read(&notice_id, now, |target| target == seat.team_id)?;
            Ok(json!({
                "status": "read", "persisted": true, "notice_id": notice_id,
                "target_team_id": seat.team_id, "read_at": read_at,
                "revision": state.revision, "already_read": already_read,
            }))
        })
        .await
    }
    pub async fn notice_snapshot(self: &Arc<Self>, user: &str, mark: Option<String>) -> Result<Value> {
        if self.inbox.get().is_none() {
            return Err(Error::Unavailable);
        }
        let visible: HashSet<_> = self
            .repo
            .list_teams_by_user(user)
            .await
            .map_err(|_| Error::Unavailable)?
            .into_iter()
            .filter(|r| r.user_id == user)
            .map(|r| r.id)
            .collect();
        self.transaction(user.into(), move |state, now| {
            if let Some(id) = mark {
                state.mark_read(&id, now, |target| visible.contains(target))?;
            }
            #[derive(Default, Serialize)]
            struct Counts {
                unread: usize,
                pending: usize,
                failed: usize,
            }
            let mut counts: BTreeMap<_, Counts> = BTreeMap::new();
            let mut items = vec![];
            for n in state
                .records
                .iter()
                .rev()
                .filter(|n| visible.contains(&n.request.target_team_id) && !n.hidden_from_inbox(now))
            {
                let c = counts.entry(&n.request.target_team_id).or_default();
                c.unread += usize::from(n.read_at.is_none());
                c.pending += usize::from(!n.status.terminal());
                c.failed += usize::from(n.status == Status::Failed);
                items.push(n);
            }
            items.sort_by_key(|n| (n.read_at.is_some() && n.status.terminal(), n.status.terminal()));
            let items = items
                .into_iter()
                .take(200)
                .map(|n| n.item(state.revision))
                .collect::<Vec<_>>();
            Ok(json!({"revision": state.revision, "counts": counts, "items": items}))
        })
        .await
    }
}
