//! Real cron, encrypted storage and Weixin polling against a loopback-only iLink.
#![cfg(feature = "weixin")]
mod common;

use aionui_ai_agent::{
    AgentInstance, AgentStreamEvent as Event, IAgentTask, IMockAgent, WorkerTaskManagerImpl,
    protocol::events::TextEventData,
};
use aionui_app::{AppConfig, AppServices, build_module_states, create_router_with_states};
use aionui_channel::{
    manager::{ChannelManager, PluginFactory},
    types::PluginConfig,
};
use aionui_cron::service::CronService;
use aionui_db::{IChannelRepository, ServerPrefStore, SqliteChannelRepository, models::AssistantUserRow};
use axum::{Json, Router, http::StatusCode, routing::post};
use common::{body_json, get_with_token, json_with_token, setup_and_login};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "system_default_user";
const ARTICLE: &str = "# Report\nλ < 1 > 0 **ok**";
const ROW: &str = "row-a";
const JOBS: &str = "/api/cron/jobs";

#[derive(Default)]
struct Script {
    prompts: Vec<String>,
    interrupt: Option<Interrupt>,
    reply: String,
    incoming: Vec<Value>,
    sent: Vec<Value>,
    responses: VecDeque<(u16, String)>,
}
enum Interrupt {
    Cancel(Box<dyn FnOnce() + Send>),
    Lag,
    Disconnect,
}
type Shared = Arc<Mutex<Script>>;
struct Agent {
    id: String,
    script: Shared,
    tx: Mutex<broadcast::Sender<Event>>,
    anchor: Option<aionui_db::AcpAnchorTicket>,
}
#[async_trait::async_trait]
impl IAgentTask for Agent {
    fn agent_type(&self) -> aionui_common::AgentType {
        aionui_common::AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.id
    }
    fn workspace(&self) -> &str {
        "."
    }
    fn status(&self) -> Option<aionui_common::ConversationStatus> {
        None
    }
    fn last_activity_at(&self) -> i64 {
        aionui_common::now_ms()
    }
    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.lock().unwrap().subscribe()
    }
    async fn matches_anchor_attempt(&self, t: &aionui_db::AcpAnchorTicket) -> bool {
        self.anchor.as_ref().is_some_and(|a| a.same_attempt(t))
    }
    async fn send_message(
        &self,
        data: aionui_ai_agent::types::SendMessageData,
    ) -> Result<(), aionui_ai_agent::AgentSendError> {
        let mut s = self.script.lock().unwrap();
        s.prompts.push(data.content);
        let mut tx = self.tx.lock().unwrap();
        tx.send(Event::Text(TextEventData {
            content: "process".into(),
        }))
        .unwrap();
        tx.send(Event::SegmentBreak).unwrap();
        if !s.reply.is_empty() {
            tx.send(Event::Text(TextEventData {
                content: s.reply.clone(),
            }))
            .unwrap();
        }
        match s.interrupt.take() {
            Some(Interrupt::Cancel(cancel)) => cancel(),
            Some(Interrupt::Lag) => {
                for _ in 0..32 {
                    tx.send(Event::Text(TextEventData { content: "tail".into() })).unwrap();
                }
            }
            Some(Interrupt::Disconnect) => {
                *tx = broadcast::channel(16).0;
                return Ok(());
            }
            None => {}
        }
        tx.send(Event::Finish(Default::default())).unwrap();
        Ok(())
    }
    async fn cancel(&self) -> Result<(), aionui_ai_agent::AgentError> {
        Ok(())
    }
    fn kill(&self, _: Option<aionui_common::AgentKillReason>) -> Result<(), aionui_ai_agent::AgentError> {
        Ok(())
    }
}
#[async_trait::async_trait]
impl IMockAgent for Agent {
    async fn set_config_option(
        &self,
        _: &str,
        _: &str,
    ) -> Result<aionui_api_types::SetConfigOptionResponse, aionui_ai_agent::AgentError> {
        Ok(aionui_api_types::SetConfigOptionResponse {
            confirmation: aionui_api_types::ConfigOptionConfirmation::Observed,
            config_options: None,
        })
    }
}

async fn ilink(script: Shared) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let inbox = script.clone();
    let app = Router::new()
        .route(
            "/ilink/bot/getupdates",
            post(move || {
                let inbox = inbox.clone();
                async move {
                    sleep(Duration::from_millis(20)).await;
                    let msgs = std::mem::take(&mut inbox.lock().unwrap().incoming);
                    Json(json!({"ret":0,"msgs":msgs}))
                }
            }),
        )
        .route(
            "/ilink/bot/sendmessage",
            post(move |Json(body): Json<Value>| {
                let script = script.clone();
                async move {
                    let (status, body) = {
                        let mut s = script.lock().unwrap();
                        s.sent.push(body);
                        s.responses.pop_front().unwrap_or((200, "{}".into()))
                    };
                    if status == 0 {
                        std::future::pending::<()>().await;
                    }
                    (StatusCode::from_u16(status).unwrap(), body)
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

struct Fixture {
    app: Router,
    services: AppServices,
    cron: Arc<CronService>,
    manager: Arc<ChannelManager>,
    factory: Arc<PluginFactory>,
    messages: tokio::sync::mpsc::Receiver<aionui_channel::types::UnifiedIncomingMessage>,
    script: Shared,
    base: String,
    token: String,
    csrf: String,
    context: String,
    conversation: String,
}
impl Fixture {
    async fn new() -> Self {
        let script = Arc::new(Mutex::new(Script {
            reply: ARTICLE.into(),
            ..Default::default()
        }));
        let base = ilink(script.clone()).await;
        let agent_script = script.clone();
        let wtm = WorkerTaskManagerImpl::new(Arc::new(move |opts: aionui_ai_agent::types::BuildTaskOptions| {
            let agent = Agent {
                id: opts.conversation_id().to_owned(),
                script: agent_script.clone(),
                tx: Mutex::new(broadcast::channel(16).0),
                anchor: opts.context.anchor_ticket().cloned(),
            };
            Box::pin(async move { Ok(AgentInstance::Mock(Arc::new(agent))) })
        }));
        let services =
            AppServices::from_config(aionui_db::init_database_memory().await.unwrap(), &AppConfig::default())
                .await
                .unwrap()
                .with_worker_task_manager(Arc::new(wtm));
        let (states, ch) = build_module_states(&services).await.unwrap();
        let cron = states.cron.cron_service.clone();
        let mut app = create_router_with_states(&services, states);
        let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
        let mut f = Self {
            app,
            services,
            cron,
            manager: ch.manager,
            factory: ch.plugin_factory,
            messages: ch.message_rx,
            script,
            base,
            token,
            csrf,
            context: Uuid::new_v4().to_string(),
            conversation: String::new(),
        };
        f.request(
            "POST",
            "/api/assistants",
            json!({"id":"cron-test","name":"Cron","agent_id":"2d23ff1c"}),
            201,
        )
        .await;
        f.conversation = f
            .request(
                "POST",
                "/api/conversations",
                json!({"type":"acp","name":"Article","extra":{}}),
                201,
            )
            .await["id"]
            .as_str()
            .unwrap()
            .into();
        f
    }
    async fn request(&self, method: &str, path: &str, body: Value, status: u16) -> Value {
        let req = if method == "GET" {
            get_with_token(path, &self.token)
        } else {
            json_with_token(method, path, body, &self.token, &self.csrf)
        };
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let code = resp.status();
        let v = body_json(resp).await;
        assert!(!v.to_string().contains(&self.context));
        assert_eq!(code.as_u16(), status, "{path} {v}");
        v["data"].clone()
    }
    async fn authorize(&self, row: &str) {
        SqliteChannelRepository::new(self.services.database.pool().clone())
            .create_user(
                OWNER,
                &AssistantUserRow {
                    id: row.into(),
                    owner_user_id: OWNER.into(),
                    platform_user_id: format!("wx-{row}"),
                    platform_type: "weixin".into(),
                    display_name: None,
                    authorized_at: aionui_common::now_ms(),
                    last_active: None,
                    session_id: None,
                },
            )
            .await
            .unwrap();
    }
    async fn enable(&self) {
        let config =
            json!({"credentials":{"bot_token":Uuid::new_v4(),"account_id":Uuid::new_v4(),"baseUrl":self.base}});
        let parsed: PluginConfig = serde_json::from_value(config.clone()).unwrap();
        assert_eq!(parsed.credentials.extra["baseUrl"], self.base);
        self.manager
            .enable_plugin(OWNER, "weixin", &config, &self.factory)
            .await
            .unwrap();
    }
    async fn inbound(&self, row: &str, n: usize) {
        let seq = || self.manager.latest_context_seq(OWNER, row);
        let before = seq().await.unwrap().seq;
        for _ in 0..n {
            self.script.lock().unwrap().incoming.push(json!({"from_user_id":format!("wx-{row}"),"context_token":self.context,"msg_id":Uuid::new_v4(),"item_list":[{"type":2,"image_item":{}}]}));
        }
        timeout(Duration::from_secs(5), async {
            while seq().await.unwrap().seq < before + n as u64 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn ready() -> Self {
        let f = Self::new().await;
        f.authorize(ROW).await;
        f.enable().await;
        f.inbound(ROW, 1).await;
        f
    }
    fn payload(&self) -> Value {
        json!({"name":Uuid::new_v4(),"message":"write report","conversation_id":self.conversation,"created_by":"user","agent_config":{"name":"Cron","assistant_id":"cron-test"},"schedule":{"kind":"every","every_ms":3600000},"delivery":{"channel":"weixin","user_id":ROW}})
    }
    async fn job(&self) -> String {
        self.request("POST", JOBS, self.payload(), 201).await["id"]
            .as_str()
            .unwrap()
            .into()
    }
    async fn view(&self, id: &str) -> Value {
        self.request("GET", &format!("{JOBS}/{id}"), Value::Null, 200).await
    }
    async fn wait(&self, id: &str, check: impl Fn(&Value) -> bool) -> Value {
        let start = tokio::time::Instant::now();
        loop {
            let v = self.view(id).await;
            assert_ne!(v["state"]["last_status"], "error", "{v}");
            if check(&v) {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(22), "stuck {v}");
            sleep(Duration::from_millis(25)).await;
        }
    }
    async fn run(&self, id: &str) -> Value {
        let count = self.view(id).await["state"]["run_count"].as_i64().unwrap();
        self.request("POST", &format!("{JOBS}/{id}/run"), json!({}), 200).await;
        let v = self
            .wait(id, |v| {
                v["state"]["run_count"] == count + 1
                    && (v.get("delivery").is_none()
                        || matches!(
                            v["delivery"]["last"]["status"].as_str(),
                            Some("accepted" | "failed" | "unknown")
                        ))
            })
            .await;
        assert_eq!(v["state"]["last_status"], "ok", "{v}");
        v["delivery"]["last"].clone()
    }
    fn sent(&self) -> Vec<Value> {
        self.script.lock().unwrap().sent.clone()
    }
    fn respond(&self, status: u16, body: &str) {
        self.script.lock().unwrap().responses.push_back((status, body.into()));
    }
    fn store(&self) -> ServerPrefStore {
        ServerPrefStore::new(
            self.services.database.pool().clone(),
            aionui_app::derive_encryption_key(&self.services.encryption_secret_raw),
        )
    }
}
fn text(v: &Value) -> &str {
    v["msg"]["item_list"][0]["text_item"]["text"].as_str().unwrap()
}

#[tokio::test]
async fn manual_sends_only_final_visible_segment() {
    let f = Fixture::ready().await;
    let id = f.job().await;
    assert_eq!(f.run(&id).await["status"], "accepted");
    assert_eq!(f.sent().len(), 1);
    assert_eq!(text(&f.sent()[0]), ARTICLE);
}

#[tokio::test]
async fn scheduled_and_unconfigured() {
    let f = Fixture::ready().await;
    let mut events = f.services.event_bus.subscribe();
    let mut payload = f.payload();
    payload.as_object_mut().unwrap().remove("delivery");
    let plain = f.request("POST", JOBS, payload, 201).await;
    assert!(plain.get("delivery").is_none());
    f.run(plain["id"].as_str().unwrap()).await;
    let mut executed = 0;
    while let Ok(event) = events.try_recv() {
        if event.name.starts_with("cron.") {
            assert!(event.data.get("delivery").is_none());
            if event.name == "cron.job-executed" {
                assert_eq!(event.data["job_id"], plain["id"]);
                assert_eq!(event.data["status"], "ok");
                executed += 1;
            }
        }
    }
    assert_eq!(executed, 1);
    assert!(f.sent().is_empty());
    let id = f.job().await;
    f.cron
        .tick(&id, f.view(&id).await["state"]["next_run_at_ms"].as_i64().unwrap())
        .await;
    let v = f.wait(&id, |v| v["delivery"]["last"]["status"] == "accepted").await;
    assert_eq!(v["state"]["last_status"], "ok");
    assert_eq!(f.sent().len(), 1);
    assert_eq!(text(&f.sent()[0]), ARTICLE);
    let mut updated = false;
    while let Ok(event) = events.try_recv() {
        assert!(!event.data.to_string().contains(&f.context));
        if event.name == "cron.job-updated" && event.data["delivery"]["last"]["status"] == "accepted" {
            assert_eq!(event.data["delivery"], v["delivery"]);
            updated = true;
        }
    }
    assert!(updated);
    let s = f.script.lock().unwrap();
    assert!(s.prompts[0].contains("[Scheduled Task Execution]"));
    assert!(s.prompts[0].contains("Task instruction:\nwrite report"));
    assert_eq!(s.prompts.len(), 2);
    assert!(s.prompts[1].contains("final visible text segment"));
    assert!(!s.prompts[1].contains("SKILL_SUGGEST"));
}

#[tokio::test]
async fn no_fallback_to_previous_article_or_process() {
    let f = Fixture::ready().await;
    let first = f.job().await;
    f.run(&first).await;
    for reply in [
        "",
        "<think>secret</think>",
        "<think>secret</think> rewritten",
        "insert-failure",
    ] {
        if reply == "insert-failure" {
            sqlx::query("CREATE TRIGGER block_article BEFORE INSERT ON messages WHEN NEW.content LIKE '%insert-failure%' BEGIN SELECT RAISE(FAIL, 'test'); END").execute(f.services.database.pool()).await.unwrap();
        }
        f.script.lock().unwrap().reply = reply.into();
        let id = f.job().await;
        assert_eq!(f.run(&id).await["reason"], "no_text", "{reply}");
    }
    assert_eq!(f.sent().len(), 1);
}

#[tokio::test]
async fn response_classification_does_not_rerun_model() {
    let f = Fixture::ready().await;
    for (i, (status, body, expected, reason)) in [
        (200, "{}", "accepted", ""),
        (200, r#"{"ret":0}"#, "accepted", ""),
        (200, r#"{"ret":-2}"#, "failed", "rejected"),
        (503, "oops", "failed", "http_error"),
        (200, "", "unknown", "unconfirmed"),
        (200, "bad", "unknown", "unconfirmed"),
        (0, "", "unknown", "unconfirmed"),
    ]
    .into_iter()
    .enumerate()
    {
        f.respond(status, body);
        let last = f.run(&f.job().await).await;
        assert_eq!(last["status"], expected, "{last}");
        assert_eq!(last["reason"].as_str().unwrap_or_default(), reason);
        assert_eq!(last["waiting_until_ms"].is_number(), reason == "rejected");
        if reason == "rejected" {
            assert_eq!(last["code"], -2);
        }
        if status == 503 {
            assert_eq!(last["http_status"], 503);
        }
        assert_eq!(f.script.lock().unwrap().prompts.len(), i + 1);
        assert_eq!(f.sent().len(), i + 1);
    }
}

#[tokio::test]
async fn resume_only_unaccepted_suffix_on_first_image_under_contention() {
    let f = Fixture::ready().await;
    f.authorize("other").await;
    let article = format!(
        "{}\n\n{}\n\n{}",
        "😀".repeat(1900),
        "\u{1}".repeat(3500),
        "尾".repeat(3000)
    );
    f.script.lock().unwrap().reply = article.clone();
    f.respond(200, "{}");
    f.respond(200, r#"{"ret":-2}"#);
    let id = f.job().await;
    let last = f.run(&id).await;
    assert_eq!(last["accepted_parts"], 1);
    assert_eq!(last["partial"], true);
    assert_eq!(f.sent().len(), 2);
    f.inbound("other", 1).await;
    f.cron.redeliver(OWNER).await;
    assert_eq!(f.sent().len(), 2);
    f.inbound(ROW, 5).await;
    futures_util::future::join_all((0..20).map(|_| f.cron.redeliver(OWNER))).await;
    let v = f.wait(&id, |v| v["delivery"]["last"]["status"] == "accepted").await;
    let sent = f.sent();
    assert_eq!(v["delivery"]["last"]["redelivered"], true);
    assert_eq!(text(&sent[1]), text(&sent[2]));
    assert_eq!(
        sent.iter()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, v)| text(v))
            .collect::<String>(),
        article
    );
    let mut ids = std::collections::HashSet::new();
    for body in &sent {
        assert!(ids.insert(Uuid::parse_str(body["msg"]["client_id"].as_str().unwrap()).unwrap()));
        assert!(text(body).encode_utf16().count() <= 4000);
        assert!(serde_json::to_vec(body).unwrap().len() <= 14000);
    }
}

impl Fixture {
    async fn reject(&self) -> String {
        let id = self.job().await;
        self.respond(200, r#"{"ret":-2}"#);
        assert!(self.run(&id).await["waiting_until_ms"].is_number());
        id
    }
    async fn edit_record(&self, id: &str, edit: impl FnOnce(&mut Value)) {
        let key = format!("server.cron_delivery.{id}");
        let pref = self.store().get(OWNER, &key).await.unwrap().unwrap();
        let mut record: Value = serde_json::from_str(&pref.value).unwrap();
        edit(&mut record);
        self.store().put(OWNER, &key, &record.to_string()).await.unwrap();
    }
    async fn restart(&mut self) {
        self.manager.shutdown().await;
        let (states, ch) = build_module_states(&self.services).await.unwrap();
        self.cron = states.cron.cron_service.clone();
        self.app = create_router_with_states(&self.services, states);
        self.manager = ch.manager;
        self.factory = ch.plugin_factory;
        self.messages = ch.message_rx;
        let row = SqliteChannelRepository::new(self.services.database.pool().clone())
            .get_plugin(OWNER, "weixin")
            .await
            .unwrap()
            .unwrap();
        let key = aionui_app::derive_encryption_key(&self.services.encryption_secret_raw);
        let cfg: PluginConfig =
            serde_json::from_str(&aionui_common::decrypt_string(&row.config, &key).unwrap()).unwrap();
        assert_eq!(cfg.credentials.extra["baseUrl"], self.base);
        self.manager.restore_plugins(OWNER, &self.factory).await.unwrap();
    }
    async fn accepted_retry(&self, id: &str) {
        self.wait(id, |v| {
            v["delivery"]["last"]["redelivered"] == true && v["delivery"]["last"]["status"] == "accepted"
        })
        .await;
    }
}

#[tokio::test]
async fn cold_start_baseline_and_interrupted_claim() {
    let mut f = Fixture::ready().await;
    let baseline = f.reject().await;
    let claimed = f.reject().await;
    let unclaimed = f.reject().await;
    f.edit_record(&baseline, |r| r["retry"]["failed_after_seq"] = Value::Null)
        .await;
    f.edit_record(&claimed, |r| {
        r["last"]["status"] = json!("sending");
        r["retry"] = Value::Null;
    })
    .await;
    f.edit_record(&unclaimed, |r| r["retry"]["failed_after_seq"] = json!(0))
        .await;
    f.restart().await;
    f.accepted_retry(&unclaimed).await;
    let view = f.view(&claimed).await;
    assert_eq!(view["delivery"]["last"]["status"], "unknown");
    assert_eq!(view["delivery"]["last"]["reason"], "interrupted");
    assert_eq!(f.run(&f.job().await).await["status"], "accepted");
    assert_eq!(f.sent().len(), 5);
    assert_eq!(f.sent()[4]["msg"]["context_token"], f.context);
    f.inbound(ROW, 1).await;
    f.accepted_retry(&baseline).await;
    assert_eq!(f.sent().len(), 6);
}

#[tokio::test]
async fn missing_context_and_stopped_plugin_recover_independently() {
    let f = Fixture::new().await;
    f.authorize(ROW).await;
    let stopped = f.job().await;
    assert_eq!(f.run(&stopped).await["reason"], "not_running");
    f.enable().await;
    let missing = f.job().await;
    assert_eq!(f.run(&missing).await["reason"], "no_context");
    assert!(f.sent().is_empty());
    f.inbound(ROW, 1).await;
    f.accepted_retry(&stopped).await;
    f.accepted_retry(&missing).await;
    assert_eq!(f.sent().len(), 2);
    let id = f.reject().await;
    f.respond(200, r#"{"ret":-2}"#);
    f.inbound(ROW, 1).await;
    let v = f
        .wait(&id, |v| {
            v["delivery"]["last"]["redelivered"] == true && v["delivery"]["last"]["status"] == "failed"
        })
        .await;
    assert!(v["delivery"]["last"].get("waiting_until_ms").is_none());
    f.inbound(ROW, 1).await;
    f.cron.redeliver(OWNER).await;
    assert_eq!(f.sent().len(), 4);
}

#[tokio::test]
async fn bot_switch_discards_old_retry_and_allows_fresh_runs() {
    let mut f = Fixture::ready().await;
    let unused = f.job().await;
    // Older records included the account at configuration time.
    f.edit_record(&unused, |r| r["bot_account_id"] = json!("legacy-bot"))
        .await;
    let id = f.reject().await;
    f.enable().await;
    f.wait(&id, |v| v["delivery"]["last"]["reason"] == "bot_changed").await;
    assert_eq!(f.run(&id).await["reason"], "no_context");
    assert_eq!(f.sent().len(), 1);
    f.context = Uuid::new_v4().to_string();
    f.inbound(ROW, 1).await;
    f.accepted_retry(&id).await;
    for job in [&id, &unused] {
        assert_eq!(f.run(job).await["status"], "accepted");
    }
    let sent = f.sent();
    assert_eq!(sent.len(), 4);
    for msg in &sent[1..] {
        assert_eq!(msg["msg"]["context_token"], f.context);
        assert_eq!(text(msg), ARTICLE);
    }
}

#[tokio::test]
async fn invalidate_on_revocation_disable_and_account_change() {
    let f = Fixture::ready().await;
    for action in ["revoke", "change", "disable"] {
        let id = f.reject().await;
        let count = f.sent().len();
        match action {
            "revoke" => f.manager.revoke_user(OWNER, ROW).await.unwrap(),
            "change" => f.enable().await,
            _ => f.manager.disable_plugin(OWNER, "weixin").await.unwrap(),
        }
        f.wait(&id, |v| v["delivery"]["last"].get("waiting_until_ms").is_none())
            .await;
        assert_eq!(f.manager.latest_context_seq(OWNER, ROW).await.unwrap().seq, 0);
        assert!(
            !f.store()
                .get(OWNER, "server.weixin_context")
                .await
                .unwrap()
                .is_some_and(|p| p.value.contains(&f.context))
        );
        if action == "revoke" {
            f.authorize(ROW).await;
        }
        if action == "disable" {
            f.enable().await;
        }
        f.inbound(ROW, 1).await;
        f.cron.redeliver(OWNER).await;
        assert_eq!(f.sent().len(), count);
    }
}

#[tokio::test]
async fn expired_deleted_retargeted_and_superseded_retries_never_send() {
    let f = Fixture::ready().await;
    f.authorize("other").await;
    let expired = f.reject().await;
    f.edit_record(&expired, |r| {
        r["retry"]["until_ms"] = json!(aionui_common::now_ms() - 1)
    })
    .await;
    let deleted = f.reject().await;
    f.cron.remove_job(OWNER, &deleted).await.unwrap();
    assert!(
        f.store()
            .get(OWNER, &format!("server.cron_delivery.{deleted}"))
            .await
            .unwrap()
            .is_none()
    );
    let retarget = f.reject().await;
    f.request(
        "PUT",
        &format!("{JOBS}/{retarget}"),
        json!({"delivery":{"channel":"weixin","user_id":"other"}}),
        200,
    )
    .await;
    let superseded = f.reject().await;
    f.run(&superseded).await;
    f.wait(&superseded, |v| v["delivery"]["last"]["status"] == "accepted")
        .await;
    f.inbound(ROW, 1).await;
    f.inbound("other", 1).await;
    f.cron.redeliver(OWNER).await;
    assert_eq!(f.sent().len(), 5);
    f.reject().await;
    f.cron.delete_jobs_by_conversation(OWNER, &f.conversation).await;
    f.inbound(ROW, 1).await;
    f.cron.redeliver(OWNER).await;
    assert_eq!(f.sent().len(), 6);
}

#[tokio::test]
async fn recipient_resolution_patch_semantics_and_helper_boundary() {
    let f = Fixture::new().await;
    let mut body = f.payload();
    body["delivery"] = json!({"channel":"weixin"});
    f.request("POST", JOBS, body.clone(), 400).await;
    f.authorize(ROW).await;
    let job = f.request("POST", JOBS, body.clone(), 201).await;
    assert_eq!(job["delivery"]["user_id"], ROW);
    f.authorize("other").await;
    f.request("POST", JOBS, body, 400).await;
    let id = job["id"].as_str().unwrap();
    let path = format!("{JOBS}/{id}");
    f.request(
        "PUT",
        &path,
        json!({"delivery":{"channel":"weixin","user_id":"wx-row-a"}}),
        400,
    )
    .await;
    for patch in [
        json!({"name":"renamed"}),
        json!({"schedule":{"kind":"cron","expr":"0 9 * * *","tz":"Asia/Tokyo"}}),
        json!({"schedule":{"kind":"cron","expr":"0 8 * * *"}}),
    ] {
        assert_eq!(f.request("PUT", &path, patch, 200).await["delivery"], job["delivery"]);
    }
    {
        let _claim = f
            .services
            .conversation_runtime_state
            .try_claim_turn(&f.conversation, "helper-test")
            .unwrap();
        for (verb, route, expected) in [
            ("GET", "list".into(), 200),
            ("POST", "create".into(), 400),
            ("PUT", format!("jobs/{id}"), 400),
        ] {
            let mut req = json_with_token(
                verb,
                &format!("/api/internal/conversation-cron/{route}"),
                json!({"name":"task","message":"update","schedule":"0 8 * * *","delivery":null}),
                &f.token,
                &f.csrf,
            );
            req.headers_mut().insert("x-aionui-user-id", OWNER.parse().unwrap());
            req.headers_mut()
                .insert("x-aionui-conversation-id", f.conversation.parse().unwrap());
            let resp = f.app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let result = body_json(resp).await;
            assert_eq!(status.as_u16(), expected, "{result}");
            if verb == "GET" {
                assert_eq!(result["data"][0]["id"], id);
                assert!(result["data"][0].get("delivery").is_none());
            }
        }
    }
    assert_eq!(f.view(id).await["delivery"], job["delivery"]);
    assert!(
        f.request("PUT", &path, json!({"delivery":null}), 200)
            .await
            .get("delivery")
            .is_none()
    );
    f.enable().await;
    f.inbound(ROW, 1).await;
    f.run(id).await;
    assert!(f.sent().is_empty());
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn server_preferences_and_diagnostics_never_disclose_context() {
    let log = Log::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let f = Fixture::ready().await;
    // Parallel fixtures may have registered shared callsites on threads with
    // no subscriber. Re-evaluate them here before exercising the failure path.
    tracing::callsite::rebuild_interest_cache();
    let id = f.job().await;
    f.respond(503, &f.context);
    assert_eq!(f.run(&id).await["reason"], "http_error");
    let prefs = f.request("GET", "/api/settings/client", Value::Null, 200).await;
    for key in ["server.weixin_context".to_owned(), format!("server.cron_delivery.{id}")] {
        assert!(prefs.get(&key).is_none());
        for value in [json!("fake"), Value::Null] {
            f.request("PUT", "/api/settings/client", json!({(key.clone()):value}), 400)
                .await;
        }
        let raw: String = sqlx::query_scalar("SELECT value FROM client_preferences WHERE user_id=? AND key=?")
            .bind(OWNER)
            .bind(&key)
            .fetch_one(f.services.database.pool())
            .await
            .unwrap();
        assert!(!raw.contains(&f.context) && !raw.contains(ROW));
        let record = f.store().get(OWNER, &key).await.unwrap().unwrap();
        assert!(!format!("{record:?}").contains(&f.context));
        sqlx::query("UPDATE client_preferences SET value=? WHERE user_id=? AND key=?")
            .bind(record.value)
            .bind(OWNER)
            .bind(&key)
            .execute(f.services.database.pool())
            .await
            .unwrap();
        let err = f.store().get(OWNER, &key).await.unwrap_err();
        assert!(!format!("{err:?} {err}").contains(&f.context));
    }
    assert!(f.manager.latest_context_seq(OWNER, ROW).await.is_err());
    let status = f.manager.get_plugin_status(OWNER).await.unwrap();
    assert!(!format!("{status:?}").contains(&f.context));
    let buf = log.0.lock().unwrap();
    assert!(!buf.is_empty());
    assert!(!String::from_utf8_lossy(&buf).contains(&f.context));
}

#[tokio::test]
async fn cancelled_lagged_and_disconnected_turns_never_send() {
    let f = Fixture::ready().await;
    let runtime = f.services.conversation_runtime_state.clone();
    let conv = f.conversation.clone();
    for interrupt in [
        Interrupt::Cancel(Box::new(move || {
            runtime.mark_cancelling(&conv);
            runtime.clear_cancelling(&conv);
        })),
        Interrupt::Lag,
        Interrupt::Disconnect,
    ] {
        f.script.lock().unwrap().interrupt = Some(interrupt);
        let id = f.job().await;
        assert_eq!(f.run(&id).await["reason"], "no_text");
        assert!(f.sent().is_empty());
    }
}

#[tokio::test]
async fn normal_chat_still_receives_and_replies_alongside_retry() {
    let mut f = Fixture::ready().await;
    let id = f.reject().await;
    for row in ["unauthorized", ROW] {
        let wx = format!("wx-{row}");
        f.script.lock().unwrap().incoming.push(json!({
            "from_user_id":wx,"context_token":f.context,"msg_id":Uuid::new_v4(),
            "item_list":[{"type":1,"text_item":{"text":"hello"}}]
        }));
        let message = timeout(Duration::from_secs(5), f.messages.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.chat_id, wx);
        assert_eq!(message.content.text, "hello");
        if row != ROW {
            f.cron.redeliver(OWNER).await;
            assert_eq!(f.sent().len(), 1);
            continue;
        }
        let reply = serde_json::from_value(json!({"type":"text","text":"ordinary reply"})).unwrap();
        f.manager
            .send_message(OWNER, "weixin", &message.chat_id, reply)
            .await
            .unwrap();
    }
    f.accepted_retry(&id).await;
    let sent = f.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent.iter().filter(|v| text(v) == ARTICLE).count(), 2);
    assert_eq!(sent.iter().filter(|v| text(v) == "ordinary reply").count(), 1);
}

#[tokio::test]
async fn twenty_simultaneous_claimants_send_once() {
    let f = Fixture::ready().await;
    let id = f.reject().await;
    // Stage a durable inbound observed just before the previous process stopped.
    f.edit_record(&id, |r| r["retry"]["failed_after_seq"] = json!(0)).await;
    futures_util::future::join_all((0..20).map(|_| f.cron.redeliver(OWNER))).await;
    f.accepted_retry(&id).await;
    assert_eq!(f.sent().len(), 2);
}
