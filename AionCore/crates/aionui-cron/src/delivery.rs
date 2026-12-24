//! Weixin delivery is independent of the cron run ledger. Only the CAS winner may send.
use super::CronService;
use crate::{
    error::CronError,
    types::{CronJob, CronSchedule, cron_job_to_response},
};
use DeliveryFailureReason as Reason;
pub use aionui_api_types::DeliveryFailureReason;
use aionui_api_types::{
    CronDeliveryDto, CronDeliveryLastDto as Last, CronDeliveryWriteDto, CronJobResponse, DeliveryChannel,
    DeliveryStatus as Status,
};
use aionui_common::{generate_prefixed_id, now_ms};
use aionui_conversation::stream_relay::FinalArticleRef;
use aionui_db::{CRON_DELIVERY_PREFIX, ServerPref, ServerPrefStore};
use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use tracing::warn;

pub struct ResolvedWeixinRecipient {
    pub user_row_id: String,
}
pub struct WeixinContextState {
    pub authorized: bool,
    pub disabled: bool,
    pub running: bool,
    pub bot_account_id: Option<String>,
    pub seq: u64,
}
#[derive(Debug, thiserror::Error)]
pub enum DeliveryPortError {
    #[error("No authorized Weixin recipient")]
    NoRecipient,
    #[error("Multiple Weixin recipients; specify user_id")]
    MultipleRecipients,
    #[error("Unauthorized Weixin recipient")]
    Unauthorized,
    #[error("Weixin is unavailable")]
    Unavailable,
}
pub enum WeixinSegmentOutcome {
    Accepted {
        consumed_bytes: usize,
        bot_account_id: String,
    },
    Failed {
        reason: Reason,
        retryable: bool,
        http_status: Option<u16>,
        code: Option<i64>,
        bot_account_id: Option<String>,
    },
    Unknown {
        reason: Reason,
        bot_account_id: Option<String>,
    },
}
#[async_trait::async_trait]
pub trait DeliveryPort: Send + Sync {
    async fn resolve_weixin_recipient(
        &self,
        owner_user_id: &str,
        requested_user_id: Option<&str>,
    ) -> Result<ResolvedWeixinRecipient, DeliveryPortError>;
    async fn is_weixin_recipient_authorized(
        &self,
        owner_user_id: &str,
        user_row_id: &str,
    ) -> Result<bool, DeliveryPortError>;
    async fn weixin_context_state(
        &self,
        owner_user_id: &str,
        user_row_id: &str,
    ) -> Result<WeixinContextState, DeliveryPortError>;
    async fn send_next_weixin_segment(
        &self,
        owner_user_id: &str,
        user_row_id: &str,
        expected_bot: Option<&str>,
        article: &FinalArticleRef,
        remaining_text: &str,
    ) -> WeixinSegmentOutcome;
}

#[derive(Default)]
pub(super) struct Delivery {
    store: OnceLock<ServerPrefStore>,
    port: OnceLock<Arc<dyn DeliveryPort>>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    user_id: String,
    generation: String,
    run: Option<String>,
    source: Option<String>,
    last: Option<Last>,
    retry: Option<Retry>,
}
#[derive(Serialize, Deserialize)]
struct Retry {
    conversation_id: String,
    message_id: String,
    content_sha256: String,
    from_byte: usize,
    accepted_parts: usize,
    bot_account_id: Option<String>,
    failed_after_seq: Option<u64>,
    until_ms: i64,
}
enum RetryDecision {
    Wait,
    Invalidate(Option<Reason>),
    Baseline(WeixinContextState),
    Send(String),
}
impl Retry {
    async fn decision(&self, port: &dyn DeliveryPort, owner: &str, user: &str) -> RetryDecision {
        use RetryDecision::*;
        if now_ms() >= self.until_ms {
            return Invalidate(None);
        }
        match port.is_weixin_recipient_authorized(owner, user).await {
            Ok(true) => {}
            Ok(false) => return Invalidate(Some(Reason::Unauthorized)),
            Err(_) => return Wait,
        }
        let Ok(ctx) = port.weixin_context_state(owner, user).await else {
            return Wait;
        };
        if let Some(reason) = ctx.invalid_reason(self.bot_account_id.as_deref()) {
            return Invalidate(Some(reason));
        }
        let Some(after) = self.failed_after_seq else {
            return Baseline(ctx);
        };
        if !ctx.running || ctx.seq <= after {
            return Wait;
        }
        ctx.bot_account_id.map_or(Wait, Send)
    }
}

impl WeixinContextState {
    fn invalid_reason(&self, bot: Option<&str>) -> Option<Reason> {
        if !self.authorized {
            Some(Reason::Unauthorized)
        } else if self.disabled {
            Some(Reason::NotRunning)
        } else if bot.is_some() && self.bot_account_id.is_some() && bot != self.bot_account_id.as_deref() {
            Some(Reason::BotChanged)
        } else {
            None
        }
    }
}
impl Record {
    fn view(self) -> CronDeliveryDto {
        CronDeliveryDto {
            channel: DeliveryChannel::Weixin,
            user_id: self.user_id,
            last: self.last,
        }
    }
    fn invalidate(&mut self, reason: Option<Reason>) {
        self.retry = None;
        self.source = None;
        self.run = None;
        if let Some(last) = &mut self.last {
            last.waiting_until_ms = None;
            if let Some(reason) = reason {
                last.reason = Some(reason);
                last.code = None;
                last.http_status = None;
            }
            if last.status == Status::Sending {
                last.status = Status::Unknown;
                last.reason = Some(Reason::Interrupted);
                last.at_ms = now_ms();
            }
        }
    }
}
fn key(id: &str) -> String {
    format!("{CRON_DELIVERY_PREFIX}{id}")
}
fn midnight(schedule: &CronSchedule, at: i64) -> i64 {
    let tz = match schedule {
        CronSchedule::Cron { tz: Some(name), .. } => name.parse().ok(),
        _ => None,
    }
    .or_else(|| iana_time_zone::get_timezone().ok()?.parse().ok())
    .unwrap_or(chrono_tz::Asia::Tokyo);
    let date = Utc.timestamp_millis_opt(at).unwrap().with_timezone(&tz).date_naive();
    let next = date.succ_opt().unwrap().and_hms_opt(0, 0, 0).unwrap();
    // Some zones skip midnight at a DST transition.
    (0..=1440)
        .find_map(|m| {
            tz.from_local_datetime(&(next + chrono::Duration::minutes(m)))
                .earliest()
        })
        .map_or(at, |t| t.timestamp_millis())
}
#[derive(Clone)]
pub(crate) struct PreparedDelivery {
    svc: CronService,
    generation: String,
    run: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArticle {
    run: String,
    article: Option<FinalArticleRef>,
}
impl std::fmt::Debug for PreparedDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedDelivery")
    }
}
impl PreparedDelivery {
    pub(crate) fn finish(self, article: Option<FinalArticleRef>) -> RunArticle {
        RunArticle { run: self.run, article }
    }
    pub(crate) async fn begin_run(self, job: &CronJob) {
        let svc = &self.svc;
        loop {
            let Ok(Some((pref, mut record))) = svc.read_delivery(&job.user_id, &job.id).await else {
                return;
            };
            if record.generation != self.generation {
                return;
            }
            record.invalidate(None);
            record.run = Some(self.run.clone());
            match svc.cas(job, &pref, &record).await {
                Ok(false) => continue,
                _ => return,
            }
        }
    }
}

impl CronService {
    pub fn connect_delivery_store(&self, store: ServerPrefStore) {
        assert!(
            self.delivery.store.set(store).is_ok(),
            "delivery store already connected"
        );
    }
    pub fn connect_delivery(&self, port: Arc<dyn DeliveryPort>) {
        assert!(self.delivery.port.set(port).is_ok(), "delivery port already connected");
    }
    pub(super) async fn resolve_delivery(
        &self,
        owner: &str,
        dto: Option<&CronDeliveryWriteDto>,
    ) -> Result<Option<ResolvedWeixinRecipient>, CronError> {
        let Some(dto) = dto else { return Ok(None) };
        let invalid = |e: DeliveryPortError| CronError::InvalidAgentConfig(e.to_string());
        let port = self
            .delivery
            .port
            .get()
            .ok_or_else(|| invalid(DeliveryPortError::Unavailable))?;
        if dto.user_id.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(invalid(DeliveryPortError::Unauthorized));
        }
        let target = port
            .resolve_weixin_recipient(owner, dto.user_id.as_deref())
            .await
            .map_err(invalid)?;
        if dto.user_id.as_ref().is_some_and(|s| s != &target.user_row_id) || target.user_row_id.trim().is_empty() {
            return Err(invalid(DeliveryPortError::Unauthorized));
        }
        Ok(Some(target))
    }
    pub(super) async fn configure(
        &self,
        job: &CronJob,
        target: Option<ResolvedWeixinRecipient>,
    ) -> Result<(), CronError> {
        let Some(target) = target else {
            return self.forget(&job.user_id, &job.id).await;
        };
        let store = self
            .delivery
            .store
            .get()
            .ok_or_else(|| CronError::Scheduler("Missing delivery store".into()))?;
        if let Some((_, old)) = self.read_delivery(&job.user_id, &job.id).await?
            && old.user_id == target.user_row_id
        {
            return Ok(());
        }
        let record = Record {
            user_id: target.user_row_id,
            generation: generate_prefixed_id("target"),
            run: None,
            source: None,
            last: None,
            retry: None,
        };
        store
            .put(&job.user_id, &key(&job.id), &serde_json::to_string(&record)?)
            .await?;
        Ok(())
    }
    pub(super) async fn forget(&self, owner: &str, id: &str) -> Result<(), CronError> {
        if let Some(store) = self.delivery.store.get() {
            store.delete(owner, &key(id)).await?;
        }
        Ok(())
    }
    async fn read_delivery(&self, owner: &str, id: &str) -> Result<Option<(ServerPref, Record)>, CronError> {
        let Some(store) = self.delivery.store.get() else {
            return Ok(None);
        };
        let Some(p) = store.get(owner, &key(id)).await? else {
            return Ok(None);
        };
        let record = serde_json::from_str(&p.value)?;
        Ok(Some((p, record)))
    }
    async fn records(&self, owner: &str) -> Result<Vec<(ServerPref, Record)>, CronError> {
        let Some(store) = self.delivery.store.get() else {
            return Ok(vec![]);
        };
        store
            .list_prefix(owner, CRON_DELIVERY_PREFIX)
            .await?
            .into_iter()
            .map(|p| {
                let record = serde_json::from_str(&p.value)?;
                Ok((p, record))
            })
            .collect()
    }
    pub async fn response(&self, job: &CronJob) -> Result<CronJobResponse, CronError> {
        let mut response = cron_job_to_response(job);
        response.delivery = self.read_delivery(&job.user_id, &job.id).await?.map(|(_, r)| r.view());
        Ok(response)
    }
    pub async fn responses(&self, owner: &str, jobs: &[CronJob]) -> Result<Vec<CronJobResponse>, CronError> {
        let mut views: HashMap<_, _> = self
            .records(owner)
            .await?
            .into_iter()
            .map(|(p, r)| (p.key, r.view()))
            .collect();
        Ok(jobs
            .iter()
            .map(|job| {
                let mut response = cron_job_to_response(job);
                response.delivery = views.remove(&key(&job.id));
                response
            })
            .collect())
    }
    async fn cas(&self, job: &CronJob, p: &ServerPref, r: &Record) -> Result<bool, CronError> {
        let Some(store) = self.delivery.store.get() else {
            return Ok(false);
        };
        if !store
            .replace_if_eq(&job.user_id, &key(&job.id), p, &serde_json::to_string(r)?)
            .await?
        {
            return Ok(false);
        }
        if let Ok(current) = self.get_job(&job.user_id, &job.id).await
            && let Ok(view) = self.response(&current).await
        {
            self.emitter.emit_job_updated(&job.user_id, &view);
        }
        Ok(true)
    }
    pub(super) async fn prepare_delivery(&self, job: &CronJob) -> Option<PreparedDelivery> {
        let (_, record) = self.read_delivery(&job.user_id, &job.id).await.ok()??;
        Some(PreparedDelivery {
            svc: self.clone(),
            generation: record.generation,
            run: generate_prefixed_id("run"),
        })
    }
    pub(super) async fn recover_interrupted(&self) {
        if self.delivery.store.get().is_none() {
            return;
        }
        let Ok(rows) = self.repo.list_all_system().await else {
            warn!("Cannot recover cron deliveries");
            return;
        };
        for row in rows {
            let Ok(job) = crate::types::cron_job_from_row(row) else {
                continue;
            };
            if let Ok(Some((p, mut r))) = self.read_delivery(&job.user_id, &job.id).await
                && (r.last.as_ref().is_some_and(|l| l.status == Status::Sending)
                    || r.retry.as_ref().is_some_and(|t| t.until_ms <= now_ms()))
            {
                r.invalidate(None);
                if self.cas(&job, &p, &r).await.is_err() {
                    warn!("Cannot recover cron delivery")
                }
            }
        }
    }
    pub(super) async fn forget_conversation(&self, owner: &str, conversation: &str) {
        let Ok(records) = self.records(owner).await else { return };
        for (mut p, mut r) in records {
            // A concurrent send can replace the in-flight source with a pending retry.
            for _ in 0..3 {
                if r.source.as_deref() != Some(conversation)
                    && !r.retry.as_ref().is_some_and(|t| t.conversation_id == conversation)
                {
                    break;
                }
                let Ok(job) = self.get_job(owner, &p.key[CRON_DELIVERY_PREFIX.len()..]).await else {
                    break;
                };
                r.invalidate(None);
                if !matches!(self.cas(&job, &p, &r).await, Ok(false)) {
                    break;
                }
                let Ok(Some(current)) = self.read_delivery(owner, &job.id).await else {
                    break;
                };
                (p, r) = current;
            }
        }
    }

    pub(super) async fn deliver(&self, owner: &str, id: &str, run: Option<RunArticle>) {
        let Some(run) = run else { return };
        let Ok(job) = self.get_job(owner, id).await else { return };
        let Ok(Some((p, r))) = self.read_delivery(owner, id).await else {
            return;
        };
        if r.run.as_ref() != Some(&run.run) {
            return;
        }
        match self.send(&job, p, r, Attempt::First(run.article)).await {
            Ok(true) => self.redeliver(owner).await,
            Err(_) => warn!("Could not record cron delivery"),
            _ => {}
        }
    }
    /// Call once after encrypted contexts are readable, before processing inbound
    /// messages, and again on each push-ready notification. Missing sequence
    /// baselines are registered once; a real zero is never treated as missing.
    pub async fn redeliver(&self, owner: &str) {
        let Some(port) = self.delivery.port.get() else { return };
        let Ok(mut records) = self.records(owner).await else {
            warn!("Could not load pending cron deliveries");
            return;
        };
        records.sort_by_key(|(_, r)| r.last.as_ref().map(|l| l.at_ms));
        for (p, mut r) in records {
            let Some(mut retry) = r.retry.take() else { continue };
            let id = &p.key[CRON_DELIVERY_PREFIX.len()..];
            let Ok(job) = self.get_job(owner, id).await else {
                continue;
            };
            match retry.decision(port.as_ref(), owner, &r.user_id).await {
                RetryDecision::Wait => continue,
                RetryDecision::Invalidate(reason) => r.invalidate(reason),
                RetryDecision::Baseline(ctx) => {
                    retry.failed_after_seq = Some(ctx.seq);
                    retry.bot_account_id = retry.bot_account_id.or(ctx.bot_account_id);
                    r.retry = Some(retry);
                }
                RetryDecision::Send(bot) => {
                    retry.bot_account_id = Some(bot);
                    if self.send(&job, p, r, Attempt::Redelivery(retry)).await.is_err() {
                        warn!("Could not record cron redelivery")
                    }
                    continue;
                }
            }
            if self.cas(&job, &p, &r).await.is_err() {
                warn!("Could not invalidate cron retry")
            }
        }
    }
    async fn article_text(&self, owner: &str, article: &FinalArticleRef) -> Option<String> {
        let row = self
            .executor
            .conversation_repo
            .get_message(owner, &article.conversation_id, &article.message_id)
            .await
            .ok()??;
        if row.hidden
            || row.r#type != "text"
            || row.conversation_id != article.conversation_id
            || row.id != article.message_id
            || row.position.as_deref() != Some("left")
            || row.status.as_deref() != Some("finish")
        {
            return None;
        }
        let content: serde_json::Value = serde_json::from_str(&row.content).ok()?;
        let text = content.get("content")?.as_str()?;
        (!text.trim().is_empty() && article.matches_content(text)).then(|| text.to_owned())
    }

    // The claim has a unique identity even when two attempts happen in one millisecond.
    async fn send(&self, job: &CronJob, p: ServerPref, mut r: Record, attempt: Attempt) -> Result<bool, CronError> {
        let owner = &job.user_id;
        let (article, mut offset, parts, redelivered, mut bot) = match attempt {
            Attempt::First(article) => (article, 0, 0, false, None),
            Attempt::Redelivery(t) => {
                if now_ms() >= t.until_ms {
                    r.invalidate(None);
                    self.cas(job, &p, &r).await?;
                    return Ok(false);
                }
                (
                    Some(FinalArticleRef {
                        conversation_id: t.conversation_id,
                        message_id: t.message_id,
                        content_sha256: t.content_sha256,
                    }),
                    t.from_byte,
                    t.accepted_parts,
                    true,
                    t.bot_account_id,
                )
            }
        };
        let claim = generate_prefixed_id("send");
        let mut last = Last {
            at_ms: now_ms(),
            status: Status::Sending,
            reason: None,
            http_status: None,
            code: None,
            partial: parts > 0,
            accepted_parts: parts,
            redelivered,
            waiting_until_ms: None,
        };
        r.retry = None;
        r.run = Some(claim.clone());
        r.source = article.as_ref().map(|a| a.conversation_id.clone());
        r.last = Some(last.clone());
        if !self.cas(job, &p, &r).await? {
            return Ok(false);
        }
        let text = match &article {
            Some(a) => self.article_text(owner, a).await,
            None => None,
        };
        let mut retry_seq = None;
        let revision = loop {
            let Some((revision, current)) = self.read_delivery(owner, &job.id).await? else {
                return Ok(false);
            };
            if current.run.as_ref() != Some(&claim) {
                return Ok(false);
            }
            let (Some(source), Some(remaining)) = (
                &article,
                text.as_ref().and_then(|t| t.get(offset..)).filter(|s| !s.is_empty()),
            ) else {
                last.status = Status::Failed;
                last.reason = Some(Reason::NoText);
                break revision;
            };
            let (outcome, seq) = if let Some(port) = self.delivery.port.get() {
                let Ok(ctx) = port.weixin_context_state(owner, &r.user_id).await else {
                    last.status = Status::Failed;
                    last.reason = Some(Reason::NotRunning);
                    break revision;
                };
                if let Some(reason) = ctx.invalid_reason(bot.as_deref()) {
                    last.status = Status::Failed;
                    last.reason = Some(reason);
                    break revision;
                }
                if bot.is_none() {
                    bot = ctx.bot_account_id;
                }
                if !ctx.running {
                    last.status = Status::Failed;
                    last.reason = Some(Reason::NotRunning);
                    if !redelivered {
                        retry_seq = Some(Some(ctx.seq));
                    }
                    break revision;
                }
                // Context lookup may have raced removal, retargeting or a new run.
                if !self
                    .read_delivery(owner, &job.id)
                    .await?
                    .is_some_and(|(_, record)| record.run.as_ref() == Some(&claim))
                {
                    return Ok(false);
                }
                let outcome = port
                    .send_next_weixin_segment(owner, &r.user_id, bot.as_deref(), source, remaining)
                    .await;
                (outcome, Some(ctx.seq))
            } else {
                last.status = Status::Failed;
                last.reason = Some(Reason::NotRunning);
                if !redelivered {
                    retry_seq = Some(None);
                }
                break revision;
            };
            match outcome {
                WeixinSegmentOutcome::Accepted {
                    consumed_bytes,
                    bot_account_id,
                } => {
                    if consumed_bytes == 0
                        || !remaining.is_char_boundary(consumed_bytes)
                        || bot.as_ref().is_some_and(|b| b != &bot_account_id)
                    {
                        last.status = Status::Unknown;
                        last.reason = Some(Reason::Unconfirmed);
                        break revision;
                    }
                    bot = Some(bot_account_id);
                    offset += consumed_bytes;
                    last.accepted_parts += 1;
                    if consumed_bytes == remaining.len() {
                        last.status = Status::Accepted;
                        break revision;
                    }
                    last.partial = true;
                    r.last = Some(last.clone());
                    if !self.cas(job, &revision, &r).await? {
                        return Ok(false);
                    }
                }
                WeixinSegmentOutcome::Unknown { reason, .. } => {
                    last.status = Status::Unknown;
                    last.reason = Some(reason);
                    break revision;
                }
                WeixinSegmentOutcome::Failed {
                    reason,
                    retryable,
                    http_status,
                    code,
                    bot_account_id,
                } => {
                    last.status = Status::Failed;
                    last.reason = Some(reason);
                    last.http_status = http_status;
                    last.code = code;
                    if !redelivered
                        && retryable
                        && matches!(
                            reason,
                            Reason::Rejected | Reason::Unreachable | Reason::NotRunning | Reason::NoContext
                        )
                    {
                        retry_seq = Some(seq);
                        bot = bot.or(bot_account_id);
                    }
                    break revision;
                }
            }
        };
        last.at_ms = now_ms();
        last.partial = last.accepted_parts > 0 && last.status != Status::Accepted;
        r.run = None;
        r.source = None;
        if let (Some(a), Some(failed_after_seq)) = (article, retry_seq) {
            let until_ms = midnight(&job.schedule, last.at_ms);
            last.waiting_until_ms = Some(until_ms);
            r.retry = Some(Retry {
                conversation_id: a.conversation_id,
                message_id: a.message_id,
                content_sha256: a.content_sha256,
                from_byte: offset,
                accepted_parts: last.accepted_parts,
                bot_account_id: bot,
                failed_after_seq,
                until_ms,
            });
        }
        r.last = Some(last);
        Ok(self.cas(job, &revision, &r).await? && r.retry.is_some())
    }
}
enum Attempt {
    First(Option<FinalArticleRef>),
    Redelivery(Retry),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::CronScheduler;
    use crate::service::CronServiceDeps;
    use aionui_db::{
        IConversationRepository, SqliteAgentMetadataRepository, SqliteAssistantDefinitionRepository,
        SqliteAssistantOverlayRepository, SqliteConversationRepository, SqliteCronRepository, SqliteSkillRepository,
        models::MessageRow,
    };
    use std::sync::Mutex;
    #[test]
    fn deadline_uses_task_midnight_including_dst() {
        let at = Utc.with_ymd_and_hms(2026, 3, 8, 5, 0, 0).unwrap().timestamp_millis();
        for (zone, hours) in [("Asia/Tokyo", 10), ("America/New_York", 23)] {
            let schedule = CronSchedule::Cron {
                tz: Some(zone.into()),
                expr: String::new(),
                description: None,
            };
            assert_eq!(midnight(&schedule, at), at + hours * 3600000);
        }
    }
    struct Mock(Mutex<Vec<WeixinSegmentOutcome>>, Mutex<Vec<&'static str>>);
    #[async_trait::async_trait]
    impl DeliveryPort for Mock {
        async fn resolve_weixin_recipient(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<ResolvedWeixinRecipient, DeliveryPortError> {
            unreachable!()
        }
        async fn is_weixin_recipient_authorized(&self, _: &str, _: &str) -> Result<bool, DeliveryPortError> {
            Ok(true)
        }
        async fn weixin_context_state(&self, _: &str, _: &str) -> Result<WeixinContextState, DeliveryPortError> {
            Ok(WeixinContextState {
                authorized: true,
                disabled: false,
                running: true,
                seq: 7,
                bot_account_id: Some(self.1.lock().unwrap().pop().unwrap_or("bot").into()),
            })
        }
        async fn send_next_weixin_segment(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
            article: &FinalArticleRef,
            text: &str,
        ) -> WeixinSegmentOutcome {
            assert_eq!(article.conversation_id, "conv_1");
            assert_eq!(article.message_id, "msg");
            assert!(matches!(text, "abc" | "bc"));
            self.0.lock().unwrap().pop().expect("unexpected send")
        }
    }
    async fn setup() -> (CronService, CronJob, FinalArticleRef) {
        let db = aionui_db::init_database_memory().await.unwrap();
        let pool = db.pool().clone();
        sqlx::query(
            "INSERT INTO users (id,username,password_hash,created_at,updated_at) VALUES ('user1','user1','unused',0,0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
        repo.create(&aionui_db::models::ConversationRow {
            id: "conv_1".into(),
            user_id: "user1".into(),
            name: "test".into(),
            r#type: "normal".into(),
            model: None,
            status: Some("pending".into()),
            source: None,
            channel_chat_id: None,
            extra: "{}".into(),
            pinned: false,
            pinned_at: None,
            created_at: 0,
            updated_at: 0,
            project_id: None,
            folder_id: None,
            name_source: None,
        })
        .await
        .unwrap();
        repo.insert_message(
            "user1",
            &MessageRow {
                id: "msg".into(),
                conversation_id: "conv_1".into(),
                msg_id: None,
                r#type: "text".into(),
                content: serde_json::json!({"content":"abc"}).to_string(),
                position: Some("left".into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: now_ms(),
                backend_turn_id: None,
            },
        )
        .await
        .unwrap();
        let (executor, emitter) = crate::executor::tests::delivery_executor(repo);
        let svc = CronService::new(CronServiceDeps {
            repo: Arc::new(SqliteCronRepository::new(pool.clone())),
            agent_metadata_repo: Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
            assistant_definition_repo: Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone())),
            assistant_overlay_repo: Arc::new(SqliteAssistantOverlayRepository::new(pool.clone())),
            skill_repo: Arc::new(SqliteSkillRepository::new(pool.clone())),
            scheduler: Arc::new(CronScheduler::new(Arc::new(|_| {}))),
            executor: Arc::new(executor),
            emitter,
            data_dir: std::env::temp_dir(),
        });
        svc.connect_delivery_store(ServerPrefStore::new(pool, [8; 32]));
        let job = crate::executor::tests::sample_job();
        svc.repo
            .insert(&crate::types::cron_job_to_row(&job).unwrap())
            .await
            .unwrap();
        svc.configure(
            &job,
            Some(ResolvedWeixinRecipient {
                user_row_id: "row".into(),
            }),
        )
        .await
        .unwrap();
        (
            svc,
            job,
            FinalArticleRef {
                conversation_id: "conv_1".into(),
                message_id: "msg".into(),
                content_sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
            },
        )
    }
    async fn first(s: &CronService, j: &CronJob, a: Option<FinalArticleRef>) -> Record {
        let (p, r) = s.read_delivery(&j.user_id, &j.id).await.unwrap().unwrap();
        s.send(j, p, r, Attempt::First(a)).await.unwrap();
        s.read_delivery(&j.user_id, &j.id).await.unwrap().unwrap().1
    }
    fn fail(reason: Reason) -> WeixinSegmentOutcome {
        WeixinSegmentOutcome::Failed {
            reason,
            retryable: true,
            http_status: None,
            code: None,
            bot_account_id: None,
        }
    }
    #[tokio::test]
    async fn bot_switch_scopes_retry_and_segments_to_one_run() {
        let (s, j, a) = setup().await;
        let port = Arc::new(Mock(Mutex::new(vec![fail(Reason::Rejected)]), Mutex::default()));
        s.connect_delivery(port.clone());
        let r = first(&s, &j, Some(a.clone())).await;
        let retry = r.retry.unwrap();
        assert_eq!(retry.bot_account_id.as_deref(), Some("bot"));
        *port.1.lock().unwrap() = vec!["B"; 4];
        assert!(matches!(
            retry.decision(port.as_ref(), &j.user_id, &r.user_id).await,
            RetryDecision::Invalidate(Some(Reason::BotChanged))
        ));
        for (outcome, status, reason) in [
            (fail(Reason::NoContext), Status::Failed, Some(Reason::NoContext)),
            (
                WeixinSegmentOutcome::Accepted {
                    consumed_bytes: 3,
                    bot_account_id: "B".into(),
                },
                Status::Accepted,
                None,
            ),
            (
                WeixinSegmentOutcome::Accepted {
                    consumed_bytes: 1,
                    bot_account_id: "B".into(),
                },
                Status::Failed,
                Some(Reason::BotChanged),
            ),
        ] {
            s.prepare_delivery(&j).await.unwrap().begin_run(&j).await;
            port.0.lock().unwrap().push(outcome);
            let r = first(&s, &j, Some(a.clone())).await;
            let last = r.last.unwrap();
            assert_eq!(last.status, status);
            assert_eq!(last.reason, reason);
            assert_eq!(last.partial, reason == Some(Reason::BotChanged));
        }
    }
    #[tokio::test]
    async fn first_attempt_classifies_and_preserves_offset() {
        let (s, j, a) = setup().await;
        let r = first(&s, &j, Some(a.clone())).await;
        assert_eq!(r.last.unwrap().reason, Some(Reason::NotRunning));
        assert!(r.retry.is_some());
        let port = Arc::new(Mock(Mutex::new(vec![]), Mutex::default()));
        s.connect_delivery(port.clone());
        for reason in [
            Reason::Rejected,
            Reason::Unreachable,
            Reason::NotRunning,
            Reason::NoContext,
            Reason::HttpError,
            Reason::Unauthorized,
            Reason::BotChanged,
        ] {
            s.prepare_delivery(&j).await.unwrap().begin_run(&j).await;
            assert!(
                s.read_delivery(&j.user_id, &j.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .1
                    .retry
                    .is_none()
            );
            *port.0.lock().unwrap() = vec![
                fail(reason),
                WeixinSegmentOutcome::Accepted {
                    consumed_bytes: 1,
                    bot_account_id: "bot".into(),
                },
            ];
            let r = first(&s, &j, Some(a.clone())).await;
            let last = r.last.unwrap();
            assert!(last.partial && last.accepted_parts == 1);
            assert_eq!(last.reason, Some(reason));
            if matches!(reason, Reason::HttpError | Reason::Unauthorized | Reason::BotChanged) {
                assert!(r.retry.is_none())
            } else {
                let retry = r.retry.unwrap();
                assert_eq!((retry.from_byte, retry.failed_after_seq), (1, Some(7)));
            }
        }
    }
    #[tokio::test]
    async fn unknown_and_changed_text_never_retry() {
        let (s, j, mut a) = setup().await;
        s.connect_delivery(Arc::new(Mock(
            Mutex::new(vec![WeixinSegmentOutcome::Unknown {
                reason: Reason::Unconfirmed,
                bot_account_id: None,
            }]),
            Mutex::default(),
        )));
        let r = first(&s, &j, Some(a.clone())).await;
        assert_eq!(r.last.unwrap().status, Status::Unknown);
        assert!(r.retry.is_none());
        a.content_sha256.clear();
        for article in [None, Some(a)] {
            let r = first(&s, &j, article).await;
            assert_eq!(r.last.unwrap().reason, Some(Reason::NoText));
            assert!(r.retry.is_none());
        }
    }
    #[tokio::test]
    async fn interrupted_claim_and_late_completion() {
        let (s, j, a) = setup().await;
        s.connect_delivery(Arc::new(Mock(
            Mutex::new(vec![WeixinSegmentOutcome::Accepted {
                consumed_bytes: 3,
                bot_account_id: "bot".into(),
            }]),
            Mutex::default(),
        )));
        let mut r = first(&s, &j, Some(a)).await;
        assert_eq!(r.last.as_ref().unwrap().status, Status::Accepted);
        let (p, _) = s.read_delivery(&j.user_id, &j.id).await.unwrap().unwrap();
        r.last.as_mut().unwrap().status = Status::Sending;
        assert!(s.cas(&j, &p, &r).await.unwrap());
        let (sending, _) = s.read_delivery(&j.user_id, &j.id).await.unwrap().unwrap();
        s.recover_interrupted().await;
        assert!(!s.cas(&j, &sending, &r).await.unwrap());
        let last = s.response(&j).await.unwrap().delivery.unwrap().last.unwrap();
        assert_eq!((last.status, last.reason), (Status::Unknown, Some(Reason::Interrupted)));
    }
}
