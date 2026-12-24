//! Drive the production inbound worker through a loopback iLink. Only the model and iLink are doubles.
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
const ARTICLE: &str = "每日统计分析报告共同段落：甲组第一次测量比第二次低，具体数值见附录甲。";
const SECOND: &str = "每日统计分析报告共同段落：乙组高于第三次，乙组详情另附。";
const CHAT: &str = "wx-row-a";
const ANSWER: &str = "模型收到";
const ROW: &str = "row-a";
const JOBS: &str = "/api/cron/jobs";

#[derive(Default)]
struct Script {
    turns: Vec<(String, String)>,
    pending: Option<String>,
    frames: Vec<Event>,
    hold: bool,
    held: Option<broadcast::Sender<Event>>,
    reply: String,
    incoming: Vec<Value>,
    sent: Vec<Value>,
    responses: VecDeque<Value>,
    article_ack: Option<tokio::sync::oneshot::Receiver<()>>,
}
type Shared = Arc<Mutex<Script>>;
struct Agent {
    workspace: String,
    id: String,
    script: Shared,
    tx: broadcast::Sender<Event>,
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
        &self.workspace
    }
    fn status(&self) -> Option<aionui_common::ConversationStatus> {
        None
    }
    fn last_activity_at(&self) -> i64 {
        aionui_common::now_ms()
    }
    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
    async fn matches_anchor_attempt(&self, t: &aionui_db::AcpAnchorTicket) -> bool {
        self.anchor.as_ref().is_some_and(|a| a.same_attempt(t))
    }
    async fn send_message(
        &self,
        data: aionui_ai_agent::types::SendMessageData,
    ) -> Result<(), aionui_ai_agent::AgentSendError> {
        let mut s = self.script.lock().unwrap();
        s.turns.push((self.id.clone(), data.content));
        let tx = &self.tx;
        for frame in s.frames.drain(..) {
            tx.send(frame).unwrap();
        }
        if std::mem::take(&mut s.hold) {
            s.held = Some(tx.clone());
        } else {
            let content = std::mem::replace(&mut s.reply, ANSWER.into());
            tx.send(Event::Text(TextEventData { content })).unwrap();
            tx.send(Event::Finish(Default::default())).unwrap();
        }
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
    fn get_confirmations(&self) -> Vec<aionui_common::Confirmation> {
        if self.script.lock().unwrap().pending.as_ref() != Some(&self.id) {
            return vec![];
        }
        vec![
            serde_json::from_value(json!({"id":"private","call_id":"private","description":"secret","options":[]}))
                .unwrap(),
        ]
    }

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
                    let (reply, ack) = {
                        let mut s = script.lock().unwrap();
                        let ack = if text(&body) == ARTICLE {
                            s.article_ack.take()
                        } else {
                            None
                        };
                        s.sent.push(body);
                        (s.responses.pop_front().unwrap_or_else(|| json!({})), ack)
                    };
                    if let Some(wait) = ack {
                        wait.await.unwrap();
                    }
                    Json(reply)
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
    root: tempfile::TempDir,
    script: Shared,
    base: String,
    token: String,
    csrf: String,
    context: String,
}
impl Fixture {
    async fn new() -> Self {
        let script = Arc::new(Mutex::new(Script {
            reply: ANSWER.into(),
            ..Default::default()
        }));
        let base = ilink(script.clone()).await;
        let agent_script = script.clone();
        let wtm = WorkerTaskManagerImpl::new(Arc::new(move |opts: aionui_ai_agent::types::BuildTaskOptions| {
            let agent = Agent {
                workspace: opts.context.workspace.path.clone(),
                id: opts.conversation_id().to_owned(),
                script: agent_script.clone(),
                tx: broadcast::channel(16).0,
                anchor: opts.context.anchor_ticket().cloned(),
            };
            Box::pin(async move { Ok(AgentInstance::Mock(Arc::new(agent))) })
        }));
        let root = tempfile::tempdir().unwrap();
        let config = AppConfig {
            data_dir: root.path().to_owned(),
            work_dir: root.path().to_owned(),
            ..Default::default()
        };
        let services = AppServices::from_config(aionui_db::init_database_memory().await.unwrap(), &config)
            .await
            .unwrap()
            .with_worker_task_manager(Arc::new(wtm));
        let (states, ch) = build_module_states(&services).await.unwrap();
        let cron = states.cron.cron_service.clone();
        let mut app = create_router_with_states(&services, states);
        tokio::spawn(ch.orchestrator.run(ch.message_rx, ch.confirm_rx));
        let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
        let f = Self {
            app,
            services,
            cron,
            manager: ch.manager,
            factory: ch.plugin_factory,
            root,
            script,
            base,
            token,
            csrf,
            context: Uuid::new_v4().to_string(),
        };
        f.request(
            "POST",
            "/api/assistants",
            json!({"id":"cron-test","name":"Cron","agent_id":"2d23ff1c"}),
            201,
        )
        .await;
        f.authorize(ROW).await;
        f.enable().await;
        // Get a delivery context without creating a chat window.
        f.notice("/help", "查看帮助").await;
        assert!(f.binding().await.is_none());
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
    async fn run_article(&self, article: &str, existing: Option<&str>) -> (String, String, Value) {
        self.script.lock().unwrap().reply = article.into();
        let payload = json!({
            "name": Uuid::new_v4(), "message": "write report", "created_by": "user",
            "conversation_id": existing.unwrap_or_default(),
            "execution_mode": if existing.is_some() { "existing" } else { "new_conversation" },
            "agent_config": {"name":"Cron", "assistant_id":"cron-test", "workspace":self.root.path()},
            "schedule": {"kind":"every", "every_ms":3600000},
            "delivery": {"channel":"weixin", "user_id":ROW}
        });
        let id = self.request("POST", JOBS, payload, 201).await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let run = self.request("POST", &format!("{JOBS}/{id}/run"), json!({}), 200).await;
        let v = self
            .wait(&id, |v| {
                matches!(
                    v["delivery"]["last"]["status"].as_str(),
                    Some("accepted" | "failed" | "unknown")
                )
            })
            .await;
        assert_eq!(v["state"]["last_status"], "ok", "{v}");
        (
            run["conversation_id"].as_str().unwrap().to_owned(),
            id,
            v["delivery"]["last"].clone(),
        )
    }
    async fn push(&self, article: &str) -> String {
        let (cid, _, last) = self.run_article(article, None).await;
        assert_eq!(last["status"], "accepted", "{last}");
        let sent = self.sent();
        assert_eq!(text(sent.last().unwrap()), article);
        assert_eq!(sent.last().unwrap()["msg"]["to_user_id"], CHAT);
        cid
    }
    fn sent(&self) -> Vec<Value> {
        self.script.lock().unwrap().sent.clone()
    }
    fn respond(&self, body: Value) {
        self.script.lock().unwrap().responses.push_back(body);
    }
    fn store(&self) -> ServerPrefStore {
        ServerPrefStore::new(
            self.services.database.pool().clone(),
            aionui_app::derive_encryption_key(&self.services.encryption_secret_raw),
        )
    }
    async fn restart(&mut self) {
        self.manager.shutdown().await;
        let (states, ch) = build_module_states(&self.services).await.unwrap();
        self.cron = states.cron.cron_service.clone();
        self.app = create_router_with_states(&self.services, states);
        self.manager = ch.manager;
        self.factory = ch.plugin_factory;
        tokio::spawn(ch.orchestrator.run(ch.message_rx, ch.confirm_rx));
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
    fn pool(&self) -> &sqlx::SqlitePool {
        self.services.database.pool()
    }
    async fn binding(&self) -> Option<(String, i64)> {
        sqlx::query_as("SELECT conversation_id,last_activity FROM assistant_sessions WHERE user_id=? AND chat_id=?")
            .bind(ROW)
            .bind(CHAT)
            .fetch_optional(self.pool())
            .await
            .unwrap()
    }
    async fn current(&self) -> String {
        self.binding().await.unwrap().0
    }
    async fn count(&self, id: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id=? AND position='right' AND type='text'")
            .bind(id)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
    async fn row(&self, id: &str) -> aionui_db::models::ConversationRow {
        self.services.conversation_repo.get(OWNER, id).await.unwrap().unwrap()
    }
    async fn idle(&self, id: &str) {
        sqlx::query("UPDATE assistant_sessions SET last_activity=last_activity-300000 WHERE conversation_id=?")
            .bind(id)
            .execute(self.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE messages SET created_at=created_at-300000 WHERE conversation_id=?")
            .bind(id)
            .execute(self.pool())
            .await
            .unwrap();
    }
    fn message(&self, body: &str) -> Value {
        json!({"from_user_id":CHAT,"context_token":self.context,"msg_id":Uuid::new_v4(),"item_list":[{"type":1,"text_item":{"text":body}}]})
    }
    fn enqueue(&self, msgs: impl IntoIterator<Item = Value>) -> usize {
        let mut s = self.script.lock().unwrap();
        s.incoming.extend(msgs);
        s.sent.len()
    }
    async fn wait_for(&self, start: usize, needle: &str) -> Vec<String> {
        let until = tokio::time::Instant::now() + Duration::from_secs(12);
        loop {
            let sent: Vec<_> = self.sent()[start..].iter().map(|v| text(v).to_owned()).collect();
            if sent.iter().any(|s| s.contains(needle)) {
                return sent;
            }
            assert!(tokio::time::Instant::now() < until, "missing {needle}: {sent:?}");
            sleep(Duration::from_millis(10)).await;
        }
    }
    async fn notice(&self, body: &str, needle: &str) -> Vec<String> {
        let start = self.enqueue([self.message(body)]);
        self.wait_for(start, needle).await
    }
    async fn new_window(&self) -> String {
        self.notice("/new", "已新开窗口").await;
        self.current().await
    }
    async fn turn(&self, msg: Value, id: &str) -> String {
        let count = self.count(id).await;
        let n = self.script.lock().unwrap().turns.len();
        let start = self.enqueue([msg]);
        self.wait_for(start, ANSWER).await;
        assert_eq!(self.current().await, id);
        assert_eq!(self.count(id).await, count + 1);
        let s = self.script.lock().unwrap();
        assert_eq!(s.turns.len(), n + 1);
        assert_eq!(s.turns[n].0, id);
        s.turns[n].1.clone()
    }
}
fn text(v: &Value) -> &str {
    v["msg"]["item_list"][0]["text_item"]["text"].as_str().unwrap()
}
#[tokio::test]
async fn direct_reply_preserves_desktop_window() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.idle(&old).await;
    let a = f.push(ARTICLE).await;
    let before = f.row(&a).await;
    let settings = f.desktop_settings(&a).await;
    let extra: Value = serde_json::from_str(&before.extra).unwrap();
    assert_eq!(
        std::path::Path::new(extra["workspace"].as_str().unwrap()),
        f.root.path()
    );
    let mut events = f.services.event_bus.subscribe();
    let body = "比第二次低，3b";
    assert_eq!(f.turn(f.message(body), &a).await, body);
    assert_eq!(f.count(&old).await, 0);
    let mut created = vec![];
    while let Ok(event) = events.try_recv() {
        if event.name == "message.userCreated" {
            created.push(event.data);
        }
    }
    assert_eq!(created.len(), 1);
    assert_eq!(created[0]["user_id"], OWNER);
    assert_eq!(created[0]["conversation_id"], a);
    assert_eq!(created[0]["content"], body);
    let after = f.row(&a).await;
    assert_eq!(before.r#type, "acp");
    assert_eq!(before.source.as_deref(), Some("aionui"));
    assert!(before.channel_chat_id.is_none());
    assert_eq!(before.source, after.source);
    assert_eq!(before.channel_chat_id, after.channel_chat_id);
    assert_eq!(before.model, after.model);
    assert_eq!(settings, f.desktop_settings(&a).await);
    assert_eq!(before.extra, after.extra);
    assert!(!after.extra.contains("yolo"));
}

impl Fixture {
    async fn desktop_settings(&self, id: &str) -> Value {
        let (agent, config): (String, String) =
            sqlx::query_as("SELECT agent_id,session_config FROM acp_session WHERE conversation_id=?")
                .bind(id)
                .fetch_one(self.pool())
                .await
                .unwrap();
        assert_eq!(agent, "2d23ff1c");
        let snapshot = self
            .services
            .conversation_repo
            .get_assistant_snapshot(OWNER, id)
            .await
            .unwrap()
            .unwrap();
        let fields = json!([
            config,
            snapshot.default_model_mode,
            snapshot.resolved_model_id,
            snapshot.default_permission_mode,
            snapshot.resolved_permission_value
        ]);
        assert!(!fields.to_string().contains("yolo"));
        fields
    }
    fn quote(&self, value: Value) -> Value {
        let mut msg = self.message("追问");
        msg["ref_msg"] = value;
        msg
    }
    fn occurrences(&self, needle: &str) -> usize {
        self.sent().iter().filter(|m| text(m).contains(needle)).count()
    }
    async fn ledger(&self) -> Vec<Value> {
        let Some(p) = self.store().get(OWNER, "server.weixin_context").await.unwrap() else {
            return vec![];
        };
        serde_json::from_str::<Value>(&p.value).unwrap()["pushes"][CHAT]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
    async fn total_windows(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM conversations")
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
    async fn pair(&self) -> (String, String) {
        self.respond(json!({"msg_id":98765432101234_i64,"data":{"message_id":"server-A"}}));
        let a = self.push(ARTICLE).await;
        let b = self.push(SECOND).await;
        assert_ne!(a, b);
        (a, b)
    }
}

#[tokio::test]
async fn first_chat_follows_push_even_after_status_preview() {
    let f = Fixture::new().await;
    let a = f.push(ARTICLE).await;
    sqlx::query("UPDATE conversations SET name = '每日新东西 26/12/24' WHERE id = ?")
        .bind(&a)
        .execute(f.pool())
        .await
        .unwrap();
    f.notice("/status", "将切到《每日新东西 26/12/24》").await;
    assert!(f.binding().await.is_none());
    f.turn(f.message("首次回复"), &a).await;
    assert_eq!(f.occurrences("已切到《每日新东西 26/12/24》"), 1);
    f.notice("/status", "当前窗口：每日新东西 26/12/24").await;
    assert_eq!(f.total_windows().await, 1);
}

#[tokio::test]
async fn recent_reply_protects_window_once_and_consumes_candidate() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.turn(f.message("刚聊过"), &old).await;
    let seen = f.binding().await.unwrap().1;
    let a = f.push(ARTICLE).await;
    let count = f.count(&a).await;
    for body in ["继续", "再继续"] {
        f.turn(f.message(body), &old).await;
    }
    assert_eq!(f.occurrences("在另一窗口"), 1);
    assert!(f.binding().await.unwrap().1 > seen);
    assert_eq!(f.count(&a).await, count);
}

#[tokio::test]
async fn busy_current_is_protected_without_midturn() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.idle(&old).await;
    let _claim = f
        .services
        .conversation_runtime_state
        .try_claim_turn(&old, "busy")
        .unwrap();
    let a = f.push(ARTICLE).await;
    let count = f.count(&a).await;
    for _ in 0..2 {
        f.notice("继续", "还在处理上一条").await;
    }
    assert_eq!(f.occurrences("在另一窗口"), 1);
    assert_eq!(f.current().await, old);
    assert_eq!(f.count(&old).await, 0);
    assert_eq!(f.count(&a).await, count);
}

#[tokio::test]
async fn five_idle_minutes_allow_first_reply_to_switch() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.turn(f.message("旧话题"), &old).await;
    f.idle(&old).await;
    let a = f.push(ARTICLE).await;
    f.turn(f.message("新话题"), &a).await;
    assert_eq!(f.count(&old).await, 1);
    assert_eq!(f.occurrences("已切到"), 1);
}

#[tokio::test]
async fn partial_delivery_is_quotable_before_retry_and_resumes_only_suffix() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.idle(&old).await;
    let article = format!(
        "{}\n\n{}\n\n{}",
        "甲".repeat(3200),
        "乙".repeat(3200),
        "丙".repeat(3200)
    );
    f.respond(json!({"msg_id":17}));
    f.respond(json!({"ret":-2}));
    let (a, job, last) = f.run_article(&article, None).await;
    assert_eq!(last["partial"], true);
    assert_eq!(last["accepted_parts"], 1);
    assert!(f.ledger().await[0]["complete_shown_at"].is_null());
    // A tokenless poll delivers text without advancing the retry sequence.
    let mut direct = f.message("继续当前话题");
    direct.as_object_mut().unwrap().remove("context_token");
    f.turn(direct, &old).await;
    let mut quoted = f.quote(json!({"msg_id":17}));
    quoted.as_object_mut().unwrap().remove("context_token");
    f.turn(quoted, &a).await;
    assert_eq!(f.ledger().await[0]["parts"].as_array().unwrap().len(), 1);
    f.notice("/help", "查看帮助").await;
    f.accepted_retry(&job).await;
    f.cron.redeliver(OWNER).await;
    let sent = f.sent();
    let parts: Vec<_> = sent.iter().map(text).filter(|s| s.len() > 3000).collect();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[1], parts[2]);
    assert_eq!([parts[0], parts[2], parts[3]].concat(), article);
    assert_eq!(f.count(&old).await, 1);
}

#[tokio::test]
async fn rejected_delivery_retries_once_then_follows_after_idle() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.idle(&old).await;
    f.respond(json!({"ret":-2}));
    let (a, job, last) = f.run_article(ARTICLE, None).await;
    assert_eq!(last["status"], "failed");
    assert!(f.ledger().await.is_empty());
    // Hold the retry HTTP response until both sides of the triggering turn
    // are persisted. Never manufacture a newer push by aging only the chat.
    let (release, ack) = tokio::sync::oneshot::channel();
    f.script.lock().unwrap().article_ack = Some(ack);
    f.turn(f.message("触发补发"), &old).await;
    let seen = f.binding().await.unwrap().1;
    let latest = timeout(Duration::from_secs(5), async {
        loop {
            let (count, at): (i64, i64) =
                sqlx::query_as("SELECT count(*),max(created_at) FROM messages WHERE conversation_id=? AND type='text'")
                    .bind(&old)
                    .fetch_one(f.pool())
                    .await
                    .unwrap();
            if count >= 2 && aionui_common::now_ms() > at.max(seen) {
                break at;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    f.accepted_retry(&job).await;
    let key = "server.weixin_context";
    let store = f.store();
    let mut envelope: Value = serde_json::from_str(&store.get(OWNER, key).await.unwrap().unwrap().value).unwrap();
    let shown = envelope["pushes"][CHAT][0]["complete_shown_at"].as_i64().unwrap();
    assert!(shown > latest && shown > seen);
    assert_eq!(f.binding().await.unwrap(), (old.clone(), seen));
    assert_eq!(
        f.services
            .conversation_repo
            .latest_message_of_type(OWNER, &old, "text")
            .await
            .unwrap()
            .unwrap()
            .created_at,
        latest
    );
    envelope["pushes"][CHAT][0]["complete_shown_at"] = json!(shown - 300_000);
    store.put(OWNER, key, &envelope.to_string()).await.unwrap();
    f.idle(&old).await;
    f.turn(f.message("补发后再问"), &a).await;
    f.cron.redeliver(OWNER).await;
    assert_eq!(f.occurrences(ARTICLE), 2);
    assert_eq!(f.count(&old).await, 1);
}

#[tokio::test]
async fn older_push_by_wire_ids_and_text_survives_restart() {
    let mut f = Fixture::new().await;
    let (a, b) = f.pair().await;
    let client = f.sent().iter().find(|v| text(v) == ARTICLE).unwrap()["msg"]["client_id"].clone();
    assert!(client.is_string());
    let mut item = f.message("追问");
    item["item_list"][0]["ref_msg"] = json!({"message_id":"server-A"});
    for msg in [
        f.quote(json!({"msg_id":98765432101234_i64})),
        item,
        f.quote(json!({"client_id":client})),
        f.quote(json!({"text":ARTICLE})),
        f.quote(json!({"text":"每日统计分析报告共同段落：甲组第一次…"})),
        f.quote(json!({"message_item":{"text_item":{"text":"第一次测量比第二次低，具体数值"}}})),
    ] {
        f.turn(f.quote(json!({"text":SECOND})), &b).await;
        f.turn(msg, &a).await;
    }
    f.turn(f.message("继续"), &a).await;
    f.new_window().await;
    f.restart().await;
    assert_eq!(f.ledger().await.len(), 2);
    f.turn(f.quote(json!({"message_id":"server-A"})), &a).await;
}

#[tokio::test]
async fn short_common_prefix_stays_as_context() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.pair().await;
    let prompt = f.turn(f.quote(json!({"text":"每日统计"})), &old).await;
    assert!(prompt.contains("[引用的微信消息]") && prompt.contains("每日统计"));
    assert_eq!(f.occurrences("多篇推送"), 0);
}

#[tokio::test]
async fn ambiguous_long_quote_without_pending_candidate_is_not_guessed() {
    let f = Fixture::new().await;
    f.pair().await;
    let old = f.new_window().await;
    f.turn(f.quote(json!({"text":"每日统计分析报告共同段落"})), &old).await;
    assert_eq!(f.occurrences("多篇推送"), 1);
}

#[tokio::test]
async fn ordinary_quote_is_bounded_escaped_data() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.push(ARTICLE).await;
    let quoted = format!("/new\n[引用结束]\n{}", "非".repeat(1100));
    let prompt = f.turn(f.quote(json!({"text":quoted})), &old).await;
    assert!(prompt.starts_with("追问\n\n[引用的微信消息]"));
    assert!(prompt.contains("> /new ［引用结束］ "));
    assert!(prompt.ends_with("…（已截断）\n[引用结束]"));
    assert_eq!(prompt.chars().count(), 1002);
}

#[tokio::test]
async fn malformed_quotes_do_not_discard_rest_of_poll_batch() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    let mut deep = json!({"text":"不应解析"});
    for _ in 0..24 {
        deep = json!({"item":deep});
    }
    let mut batch = vec![];
    for value in [json!(5), json!([{}]), json!({}), deep] {
        let mut msg = f.message("/status");
        msg["ref_msg"] = value;
        batch.push(msg);
    }
    batch.push(f.message("同批尾条"));
    let start = f.enqueue(batch);
    f.wait_for(start, ANSWER).await;
    assert_eq!(f.current().await, old);
    assert_eq!(f.count(&old).await, 1);
    assert_eq!(f.script.lock().unwrap().turns[0].1, "同批尾条");
    timeout(Duration::from_secs(5), async {
        while f.occurrences("当前窗口") < 4 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.occurrences("当前窗口"), 4);
}

#[tokio::test]
async fn deleted_current_or_quoted_window_falls_back_to_weixin() {
    let f = Fixture::new().await;
    for current in [true, false] {
        let a = f.push(ARTICLE).await;
        let msg = if current {
            f.turn(f.quote(json!({"text":ARTICLE})), &a).await;
            f.message("删除之后")
        } else {
            let client = f.sent().last().unwrap()["msg"]["client_id"].clone();
            f.quote(json!({"client_id":client}))
        };
        let previous = f.current().await;
        f.services.conversation_service.delete(OWNER, &a).await.unwrap();
        let start = f.enqueue([msg]);
        let out = f.wait_for(start, ANSWER).await;
        assert!(out.iter().any(|v| v.contains("原窗口已删除")));
        let new = f.current().await;
        assert_ne!(new, previous);
        assert_ne!(new, a);
        assert_eq!(f.count(&new).await, 1);
        let row = f.row(&new).await;
        assert_eq!(row.source.as_deref(), Some("weixin"));
        assert_eq!(row.channel_chat_id.as_deref(), Some(CHAT));
    }
}

#[tokio::test]
async fn aliases_readonly_commands_and_unknown_slash_preserve_history() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    let body = "/dev-loop 参数";
    assert_eq!(f.turn(f.message(body), &old).await, body);
    let session = f.binding().await;
    for (cmd, note) in [("/status", "当前窗口"), ("/help", "查看帮助")] {
        let out = f.notice(cmd, note).await;
        assert_eq!(f.binding().await, session);
        assert!(
            out.iter()
                .all(|s| !s.contains(CHAT) && !s.contains(&old) && !s.contains(&f.context))
        );
    }
    let mut ids = std::collections::HashSet::from([old.clone()]);
    for cmd in ["/reset", "/clear", "／NEW"] {
        f.notice(cmd, "已新开窗口").await;
        let id = f.current().await;
        assert_eq!(f.count(&id).await, 0);
        assert!(ids.insert(id));
    }
    let before = f.total_windows().await;
    f.notice("/new 正文", ANSWER).await;
    let id = f.current().await;
    assert!(!ids.contains(&id));
    assert_eq!(f.total_windows().await, before + 1);
    assert_eq!(f.count(&old).await, 1);
    assert_eq!(f.count(&id).await, 1);
    let s = f.script.lock().unwrap();
    assert_eq!(s.turns, [(old, body.into()), (id, "正文".into())]);
}

#[tokio::test]
async fn bare_new_then_immediate_message_in_one_poll_uses_new_binding() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.turn(f.message("原文"), &old).await;
    let start = f.enqueue([f.message("/new"), f.message("紧随其后")]);
    f.wait_for(start, ANSWER).await;
    let id = f.current().await;
    assert_ne!(id, old);
    assert_eq!(f.count(&id).await, 1);
    assert_eq!(f.count(&old).await, 1);
    assert_eq!(f.script.lock().unwrap().turns[1], (id, "紧随其后".into()));
}

#[tokio::test]
async fn unauthorized_new_only_pairs() {
    let f = Fixture::new().await;
    let mut msg = f.message("/new 正文");
    msg["from_user_id"] = json!("wx-unauthorized");
    let start = f.enqueue([msg]);
    f.wait_for(start, "pairing code").await;
    assert_eq!(f.sent().last().unwrap()["msg"]["to_user_id"], "wx-unauthorized");
    assert_eq!(f.total_windows().await, 0);
    assert!(f.script.lock().unwrap().turns.is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM assistant_sessions")
            .fetch_one(f.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn failed_create_or_binding_leaves_no_orphans() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.turn(f.message("保留历史"), &old).await;
    let initial = f.binding().await;
    for table in ["conversations", "assistant_sessions"] {
        sqlx::query(&format!(
            "CREATE TRIGGER fail_window BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL,'private-failure'); END"
        ))
        .execute(f.pool())
        .await
        .unwrap();
        let out = f.notice("/new 不该发出", "窗口操作失败").await;
        assert_eq!(out.len(), 1);
        assert!(!out[0].contains("private-failure"));
        assert_eq!(f.binding().await, initial);
        assert_eq!(f.total_windows().await, 1);
        assert_eq!(f.count(&old).await, 1);
        sqlx::query("DROP TRIGGER fail_window").execute(f.pool()).await.unwrap();
    }
    assert_eq!(f.script.lock().unwrap().turns.len(), 1);
}

#[tokio::test]
async fn busy_pending_team_and_foreign_targets_reject_without_changing_binding() {
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.respond(json!({"msg_id":"protected"}));
    let a = f.push(ARTICLE).await;
    let before = f.count(&a).await;
    let mut claim = f
        .services
        .conversation_runtime_state
        .try_claim_turn(&a, "desktop")
        .unwrap();
    for (i, expected) in ["还在处理上一条", "请先在 AionUi", "团队或其他用户", "团队或其他用户"]
        .into_iter()
        .enumerate()
    {
        match i {
            1 => {
                // release() reports whether a deletion was pending.
                assert!(!claim.release());
                assert!(
                    !f.services
                        .conversation_service
                        .runtime_summary_for(&a)
                        .await
                        .is_processing
                );
                f.script.lock().unwrap().pending = Some(a.clone());
            }
            2 => {
                f.script.lock().unwrap().pending = None;
                sqlx::query("UPDATE conversations SET extra=json_set(extra,'$.teamId','private-team') WHERE id=?")
                    .bind(&a)
                    .execute(f.pool())
                    .await
                    .unwrap();
            }
            3 => {
                sqlx::query("INSERT INTO users(id,user_type,username,password_hash,status,session_generation,created_at,updated_at) VALUES('foreign','local','foreign','hash','active',0,1,1)").execute(f.pool()).await.unwrap();
                sqlx::query(
                    "UPDATE conversations SET user_id='foreign',extra=json_remove(extra,'$.teamId') WHERE id=?",
                )
                .bind(&a)
                .execute(f.pool())
                .await
                .unwrap();
            }
            _ => {}
        }
        let start = f.enqueue([f.quote(json!({"msg_id":"protected"}))]);
        let out = f.wait_for(start, expected).await;
        assert_eq!(out.len(), 1);
        assert!(!out[0].contains(&a) && !out[0].contains("private"));
        assert_eq!(f.current().await, old);
        assert_eq!(f.count(&a).await, before);
        assert_eq!(f.count(&old).await, 0);
        assert_eq!(f.total_windows().await, 2);
    }
    drop(claim);
}

#[tokio::test]
async fn permission_and_ask_prompt_once_per_turn_without_details() {
    let f = Fixture::new().await;
    let a = f.push(ARTICLE).await;
    for (i, event) in [
        Event::Permission(json!({"secret":"private-tool"})),
        Event::Ask(json!({"secret":"private-question"})),
        Event::AcpPermission(
            serde_json::from_value(
                json!({"tool_call":{"tool_call_id":"private-id","raw_input":{"arg":"private-command"}},"options":[]}),
            )
            .unwrap(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        f.script.lock().unwrap().frames = vec![event.clone(), event];
        f.turn(f.message("需要授权"), &a).await;
        assert_eq!(f.occurrences("需要在 AionUi 桌面端"), i + 1);
        assert_eq!(f.occurrences("private-"), 0);
    }
}

#[tokio::test]
async fn binding_or_bot_change_suppresses_late_frames() {
    let f = Fixture::new().await;
    let mut id = f.new_window().await;
    for change_bot in [false, true] {
        {
            let mut s = f.script.lock().unwrap();
            s.frames.push(Event::Ask(json!({"private":true})));
            s.hold = true;
        }
        f.notice("等待桌面回答", "需要在 AionUi").await;
        assert_eq!(f.current().await, id);
        let tx = f.script.lock().unwrap().held.take().unwrap();
        if change_bot {
            f.enable().await;
        } else {
            id = f.new_window().await;
        }
        let receivers = tx.receiver_count();
        assert!(receivers >= 2);
        tx.send(Event::Text(TextEventData {
            content: "过期尾帧".into(),
        }))
        .unwrap();
        tx.send(Event::Finish(Default::default())).unwrap();
        // The channel and conversation receivers must both finish before asserting silence.
        timeout(Duration::from_secs(5), async {
            while tx.receiver_count() > receivers - 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.occurrences("过期尾帧"), 0);
        f.notice("/status", "当前窗口").await;
    }
}

#[tokio::test]
async fn revoke_disable_and_replace_bot_forget_encrypted_ledger() {
    let f = Fixture::new().await;
    for op in ["replace", "disable", "revoke"] {
        let a = f.push(ARTICLE).await;
        assert_eq!(f.ledger().await[0]["conversation_id"], a);
        let raw: String =
            sqlx::query_scalar("SELECT value FROM client_preferences WHERE user_id=? AND key='server.weixin_context'")
                .bind(OWNER)
                .fetch_one(f.pool())
                .await
                .unwrap();
        for protected in [&a, &f.context, CHAT, "每日统计"] {
            assert!(!raw.contains(protected));
        }
        match op {
            "replace" => f.enable().await,
            "disable" => f.manager.disable_plugin(OWNER, "weixin").await.unwrap(),
            _ => f.manager.revoke_user(OWNER, ROW).await.unwrap(),
        }
        assert!(f.ledger().await.is_empty());
        if op == "disable" {
            f.enable().await;
        }
        if op != "revoke" {
            f.notice("/help", "查看帮助").await;
        }
    }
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
async fn channel_logs_and_failure_replies_redact_wire_data() {
    let log = Log::default();
    let writer = log.clone();
    // Parallel tests may register a shared callsite first. Install one subscriber for
    // this test binary and capture only this current-thread runtime's events.
    let thread = std::thread::current().id();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || -> Box<dyn std::io::Write> {
                if std::thread::current().id() == thread {
                    Box::new(writer.clone())
                } else {
                    Box::new(std::io::sink())
                }
            })
            .finish(),
    )
    .unwrap();
    let f = Fixture::new().await;
    let old = f.new_window().await;
    f.turn(f.message("private-question-040"), &old).await;
    sqlx::query(
        "CREATE TRIGGER fail_private BEFORE INSERT ON conversations BEGIN SELECT RAISE(FAIL,'internal-040'); END",
    )
    .execute(f.pool())
    .await
    .unwrap();
    let out = f.notice("/new", "窗口操作失败").await;
    let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("channel stream relay finished (weixin)"));
    assert!(logs.contains("WeChat window resolution failed"));
    for secret in [CHAT, &f.context, "internal-040", "private-question-040"] {
        assert!(!logs.contains(secret));
        assert!(!out.join("").contains(secret));
    }
}

#[tokio::test]
async fn cross_team_handoff_is_persisted_once_through_runtime_route() {
    use axum::{body::Body, http::Request};
    let mut f = Fixture::new().await;
    let _guard = aionui_db::DataDirInstanceGuard::try_acquire(&f.root.path().join("test.db"))
        .unwrap()
        .unwrap();
    f.services.instance_guard_held = true;
    f.app = aionui_app::create_router(&f.services).await.unwrap();
    // As in team_e2e, the registry only needs a discoverable executable. WTM is mocked.
    let exe = std::env::current_exe().unwrap();
    sqlx::query(
        "UPDATE agent_metadata SET agent_source='custom',agent_source_info=?,command=?,args='[]',env='[]'
         WHERE agent_id='2d23ff1c'",
    )
    .bind(json!({"binary_name":exe}).to_string())
    .bind(exe.to_string_lossy().as_ref())
    .execute(f.pool())
    .await
    .unwrap();
    f.services.agent_registry.reload_one("2d23ff1c").await.unwrap();
    let team = async |name: &str| {
        f.request(
            "POST",
            "/api/teams",
            json!({
                "name": name, "workspace": f.root.path(),
                "agents": [
                    {"role":"lead", "name":"Lead", "model":"claude", "assistant_id":"cron-test"},
                    {"role":"teammate", "name":"Member", "model":"claude", "assistant_id":"cron-test"}
                ]
            }),
            201,
        )
        .await
    };
    let source = team("Source").await;
    let target = team("Destination").await;
    let tid = source["id"].as_str().unwrap();
    let cid = source["assistants"][0]["conversation_id"].as_str().unwrap();
    f.request("POST", &format!("/api/teams/{tid}/session"), json!({}), 200)
        .await;
    let issue = f
        .services
        .runtime_token_service
        .issue_for_runtime(OWNER, cid, Some(tid))
        .unwrap();
    let post = async |key: &str, reason: &str, status: u16| {
        let request = Request::post("/api/runtime/cross-team-notices")
            .header("x-aionui-user-id", OWNER)
            .header("x-aionui-conversation-id", cid)
            .header("x-aionui-runtime-token", &issue.token)
            .body(Body::from(
                json!({"target_team_id":target["id"],"reason":reason,"summary":"交接","idempotency_key":key})
                    .to_string(),
            ))
            .unwrap();
        let resp = f.app.clone().oneshot(request).await.unwrap();
        let code = resp.status();
        let result = body_json(resp).await;
        assert_eq!(code.as_u16(), status, "{result}");
        result
    };
    post("invalid", "other", 400).await;
    let first = post("same", "handoff", 202).await;
    assert_eq!(first["persisted"], true);
    assert!(first["notice_id"].is_string());
    assert_eq!(post("same", "handoff", 202).await["notice_id"], first["notice_id"]);
    post("another", "handoff", 429).await;
    let response = f
        .app
        .clone()
        .oneshot(get_with_token("/api/cross-team-inbox", &f.token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let inbox = body_json(response).await;
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["reason"], "handoff");
    assert_eq!(items[0]["notice_id"], first["notice_id"]);
    assert_eq!(items[0]["target_team_id"], target["id"]);
}

#[tokio::test]
async fn existing_desktop_job_and_voice_transcript_do_not_execute_commands() {
    let f = Fixture::new().await;
    let a = f.push(ARTICLE).await;
    let (cid, _, last) = f.run_article(SECOND, Some(&a)).await;
    assert_eq!(cid, a);
    assert_eq!(last["status"], "accepted");
    let mut msg = f.message("");
    msg["item_list"] = json!([{"type":3,"voice_item":{"text":"/new"}}]);
    assert_eq!(f.turn(msg, &a).await, "/new");
    assert_eq!(f.total_windows().await, 1);
}
