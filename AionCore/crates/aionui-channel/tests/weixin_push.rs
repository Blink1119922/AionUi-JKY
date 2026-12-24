#![cfg(feature = "weixin")]

use aionui_channel::{
    manager::{ChannelManager, PluginFactory},
    message_service::ChannelMessageService,
    plugins::create_plugin,
    push::{WeixinReason, WeixinSegment},
};
use aionui_db::{
    IChannelRepository, ServerPrefStore, SqliteChannelRepository, WEIXIN_CONTEXT_KEY, models::AssistantUserRow,
};
use aionui_realtime::BroadcastEventBus;
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, mpsc};

const OWNER: &str = "system_default_user";
const WX: &str = "private-wx";
const TOKEN: &str = "private-token";

struct Fixture {
    pool: sqlx::SqlitePool,
    repo: Arc<dyn IChannelRepository>,
    store: ServerPrefStore,
    url: String,
    updates: mpsc::Sender<Value>,
    sent: mpsc::Receiver<Value>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Fixture {
    async fn new() -> Self {
        let db = aionui_db::init_database_memory().await.unwrap();
        let repo = Arc::new(SqliteChannelRepository::new(db.pool().clone()));
        let store = ServerPrefStore::new(db.pool().clone(), [7; 32]);
        let (updates, rx) = mpsc::channel::<Value>(16);
        let rx = Arc::new(Mutex::new(rx));
        let (tx, sent) = mpsc::channel(16);
        let app = Router::new()
            .route(
                "/ilink/bot/getupdates",
                post(move || {
                    let rx = rx.clone();
                    async move { Json(rx.lock().await.recv().await.unwrap_or_default()) }
                }),
            )
            .route(
                "/ilink/bot/sendmessage",
                post(move |Json(body): Json<Value>| {
                    let tx = tx.clone();
                    async move {
                        use axum::http::StatusCode;
                        let text = body["msg"]["item_list"][0]["text_item"]["text"].as_str().unwrap();
                        let result = match text {
                            "http" => (StatusCode::SERVICE_UNAVAILABLE, TOKEN),
                            "business" => (StatusCode::BAD_GATEWAY, r#"{"ret":-6}"#),
                            "client" => (StatusCode::FORBIDDEN, TOKEN),
                            "unknown" => (StatusCode::OK, TOKEN),
                            _ if text.starts_with("reject") => {
                                (StatusCode::OK, r#"{"ret":-2,"errmsg":"private-token"}"#)
                            }
                            "tail" => (StatusCode::OK, r#"{"data":{"message_id":18446744073709551615}}"#),
                            _ => (StatusCode::OK, "{}"),
                        };
                        tx.send(body).await.unwrap();
                        result
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            pool: db.pool().clone(),
            repo,
            store,
            url,
            updates,
            sent,
            server,
        }
    }
    fn config(&self, bot: &str) -> Value {
        json!({"credentials":{"bot_token":"private-bot-token","account_id":bot,"baseUrl":self.url}})
    }
    fn manager(&self) -> (Arc<ChannelManager>, mpsc::UnboundedReceiver<String>) {
        let manager = Arc::new(
            ChannelManager::new(
                self.repo.clone(),
                Arc::new(BroadcastEventBus::new(32)),
                [7; 32],
                mpsc::channel(16).0,
                mpsc::channel(16).0,
            )
            .with_weixin_contexts(self.store.clone()),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        manager.on_push_ready(move |owner| {
            let _ = tx.send(owner);
        });
        (manager, rx)
    }
    async fn authorize(&self, id: &str, wx: &str) {
        self.repo
            .create_user(
                OWNER,
                &AssistantUserRow {
                    id: id.into(),
                    owner_user_id: OWNER.into(),
                    platform_user_id: wx.into(),
                    platform_type: "weixin".into(),
                    authorized_at: 1,
                    display_name: None,
                    last_active: None,
                    session_id: None,
                },
            )
            .await
            .unwrap();
    }
    async fn history(&self) -> Value {
        let saved = self.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().unwrap();
        serde_json::from_str::<Value>(&saved.value).unwrap()["pushes"][WX].clone()
    }
    async fn inbound(&self, wx: &str) {
        self.updates
            .send(json!({"msgs":[{"from_user_id":wx,"context_token":TOKEN,"item_list":[{"type":2}]}]}))
            .await
            .unwrap();
    }
}
fn source() -> aionui_conversation::stream_relay::FinalArticleRef {
    aionui_conversation::stream_relay::FinalArticleRef {
        conversation_id: "window".into(),
        message_id: "article".into(),
        content_sha256: "hash".into(),
    }
}
fn factory() -> PluginFactory {
    Box::new(create_plugin)
}
async fn ready(rx: &mut mpsc::UnboundedReceiver<String>) {
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .as_deref(),
        Some(OWNER)
    );
}
#[tokio::test]
async fn resolve_only_unique_owned_weixin_row() {
    let f = Fixture::new().await;
    let (m, _) = f.manager();
    assert!(matches!(
        m.resolve_weixin_recipient(OWNER, None).await,
        Err(aionui_channel::error::ChannelError::InvalidConfig(_))
    ));
    f.authorize("r", WX).await;
    assert_eq!(m.resolve_weixin_recipient(OWNER, None).await.unwrap(), "r");
    assert!(m.resolve_weixin_recipient("other", Some("r")).await.is_err());
    assert!(m.resolve_weixin_recipient(OWNER, Some(WX)).await.is_err());
    f.authorize("r2", "wx2").await;
    assert!(matches!(
        m.resolve_weixin_recipient(OWNER, None).await,
        Err(aionui_channel::error::ChannelError::InvalidConfig(_))
    ));
    assert_eq!(m.resolve_weixin_recipient(OWNER, Some("r2")).await.unwrap(), "r2");
}

#[tokio::test]
async fn image_updates_restore_and_step_through_exact_text() {
    let mut f = Fixture::new().await;
    f.authorize("r", WX).await;
    let (m, mut events) = f.manager();
    f.inbound("stranger").await;
    f.inbound(WX).await;
    m.test_plugin("weixin", serde_json::from_value(f.config("test")).unwrap(), &factory())
        .await
        .unwrap();
    assert!(events.try_recv().is_err());
    assert!(f.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().is_none());
    m.enable_plugin(OWNER, "weixin", &f.config("bot"), &factory())
        .await
        .unwrap();
    ready(&mut events).await;
    ready(&mut events).await;
    let seq = m.latest_context_seq(OWNER, "r").await.unwrap().seq;
    assert_eq!(seq, 1);
    f.inbound(WX).await;
    ready(&mut events).await;
    assert_eq!(m.latest_context_seq(OWNER, "r").await.unwrap().seq, 2);
    m.shutdown().await;
    let saved = f.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().unwrap();
    assert!(!saved.value.contains("stranger"));
    assert!(!format!("{saved:?}").contains(TOKEN));
    let (m, mut events) = f.manager();
    let cold = m.latest_context_seq(OWNER, "r").await.unwrap();
    assert!(!cold.running);
    assert_eq!(cold.seq, 2);
    assert_eq!(cold.bot_account_id.as_deref(), Some("bot"));
    m.restore_plugins(OWNER, &factory()).await.unwrap();
    ready(&mut events).await;
    let chat = ChannelMessageService::build_streaming_message("reject ordinary");
    let err = m.send_message(OWNER, "weixin", WX, chat).await.unwrap_err();
    assert!(matches!(
        err,
        aionui_channel::error::ChannelError::Rejected { status: 200, code: -2 }
    ));
    assert_eq!(f.sent.recv().await.unwrap()["msg"]["context_token"], TOKEN);
    assert!(events.try_recv().is_err());
    let article = format!("λ < 1 > 0 **原文**\n\nreject{}", "🌏".repeat(5000));
    let first = m.send_next_weixin_segment(OWNER, "r", None, &source(), &article).await;
    let WeixinSegment::Accepted {
        consumed_bytes,
        bot_account_id,
    } = first
    else {
        panic!("{first:?}")
    };
    assert_eq!(bot_account_id, "bot");
    let wire = f.sent.recv().await.unwrap();
    assert_eq!(wire["msg"]["context_token"], TOKEN);
    assert_eq!(wire["msg"]["to_user_id"], WX);
    assert_eq!(
        wire["msg"]["item_list"][0]["text_item"]["text"],
        "λ < 1 > 0 **原文**\n\n"
    );
    let next = m
        .send_next_weixin_segment(OWNER, "r", Some("bot"), &source(), &article[consumed_bytes..])
        .await;
    assert!(matches!(
        next,
        WeixinSegment::Failed {
            reason: WeixinReason::Rejected,
            code: Some(-2),
            http_status: Some(200),
            retryable: true,
            ..
        }
    ));
    let second = f.sent.recv().await.unwrap();
    assert_ne!(wire["msg"]["client_id"], second["msg"]["client_id"]);
    assert!(!format!("{next:?}").contains(TOKEN));
    let records = f.history().await;
    assert_eq!(records[0]["parts"][0]["ids"][0], wire["msg"]["client_id"]);
    assert_eq!(records[0]["parts"][0]["head"], "λ<1>0**原文**");
    assert!(records[0]["complete_shown_at"].is_null());
    assert_eq!(records[0]["parts"].as_array().unwrap().len(), 1);
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", Some("bot"), &source(), "tail")
            .await,
        WeixinSegment::Accepted { .. }
    ));
    let _ = f.sent.recv().await.unwrap();
    let records = f.history().await;
    assert_eq!(records[0]["parts"][1]["ids"][1], "18446744073709551615");
    assert!(records[0]["complete_shown_at"].is_i64());
    m.settle_weixin_pushes(OWNER).await.unwrap();
    let settled = f.history().await;
    assert!(settled[0]["complete_shown_at"].is_null());
    assert_eq!(settled[0]["parts"], records[0]["parts"]);
    let saved = f.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().unwrap();
    let mut orphan: Value = serde_json::from_str(&saved.value).unwrap();
    orphan["users"] = json!({});
    f.store
        .put(OWNER, WEIXIN_CONTEXT_KEY, &orphan.to_string())
        .await
        .unwrap();
    m.revoke_user(OWNER, "r").await.unwrap();
    assert!(f.history().await.is_null());
    assert!(f.sent.try_recv().is_err());
    m.shutdown().await;
}

#[tokio::test]
async fn bot_replacement_revocation_and_disable_invalidate_credentials() {
    let mut f = Fixture::new().await;
    f.authorize("r", WX).await;
    let (m, mut events) = f.manager();
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", None, &source(), "a").await,
        WeixinSegment::Failed {
            reason: WeixinReason::NotRunning,
            retryable: true,
            ..
        }
    ));
    m.enable_plugin(OWNER, "weixin", &f.config("bot"), &factory())
        .await
        .unwrap();
    ready(&mut events).await;
    f.inbound(WX).await;
    ready(&mut events).await;
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", None, &source(), "push").await,
        WeixinSegment::Accepted { .. }
    ));
    f.sent.recv().await.unwrap();
    assert!(f.history().await.is_array());
    m.enable_plugin(OWNER, "weixin", &f.config("new"), &factory())
        .await
        .unwrap();
    ready(&mut events).await;
    assert!(f.history().await.is_null());
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", Some("bot"), &source(), "a")
            .await,
        WeixinSegment::Failed {
            reason: WeixinReason::BotChanged,
            retryable: false,
            ..
        }
    ));
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", None, &source(), "a").await,
        WeixinSegment::Failed {
            reason: WeixinReason::NoContext,
            retryable: true,
            ..
        }
    ));
    f.inbound(WX).await;
    ready(&mut events).await;
    f.authorize("r2", "wx2").await;
    f.inbound("wx2").await;
    ready(&mut events).await;
    m.revoke_user(OWNER, "r").await.unwrap();
    ready(&mut events).await;
    assert!(matches!(
        m.send_next_weixin_segment(OWNER, "r", None, &source(), "a").await,
        WeixinSegment::Failed {
            reason: WeixinReason::Unauthorized,
            retryable: false,
            ..
        }
    ));
    let saved = f.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().unwrap();
    assert!(!saved.value.contains(WX));
    assert!(saved.value.contains("wx2"));
    assert!(f.sent.try_recv().is_err());
    let chat = ChannelMessageService::build_streaming_message("pairing");
    m.send_message(OWNER, "weixin", WX, chat).await.unwrap();
    assert!(f.sent.recv().await.unwrap()["msg"].get("context_token").is_none());
    m.disable_plugin(OWNER, "weixin").await.unwrap();
    ready(&mut events).await;
    assert!(f.store.get(OWNER, WEIXIN_CONTEXT_KEY).await.unwrap().is_none());
    assert!(m.latest_context_seq(OWNER, "r2").await.unwrap().disabled);
    assert!(f.sent.try_recv().is_err());
}

#[tokio::test]
async fn failed_history_write_does_not_change_an_accepted_delivery_or_trigger_replay() {
    let mut f = Fixture::new().await;
    f.authorize("r", WX).await;
    let (m, mut events) = f.manager();
    m.enable_plugin(OWNER, "weixin", &f.config("bot"), &factory())
        .await
        .unwrap();
    ready(&mut events).await;
    f.inbound(WX).await;
    ready(&mut events).await;
    sqlx::query(
        "CREATE TRIGGER reject_ledger BEFORE INSERT ON client_preferences BEGIN SELECT RAISE(ABORT,'secret'); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let result = m.send_next_weixin_segment(OWNER, "r", None, &source(), "tail").await;
    assert_eq!(
        result,
        WeixinSegment::Accepted {
            consumed_bytes: 4,
            bot_account_id: "bot".into()
        }
    );
    assert_eq!(
        f.sent.recv().await.unwrap()["msg"]["item_list"][0]["text_item"]["text"],
        "tail"
    );
    assert!(f.history().await.is_null());
    assert!(events.try_recv().is_err());
    assert!(f.sent.try_recv().is_err());
    m.shutdown().await;
}

#[tokio::test]
async fn wire_outcome_controls_retry_and_never_replays_on_its_own() {
    let mut f = Fixture::new().await;
    f.authorize("r", WX).await;
    let (m, mut events) = f.manager();
    m.enable_plugin(OWNER, "weixin", &f.config("bot"), &factory())
        .await
        .unwrap();
    ready(&mut events).await;
    f.inbound(WX).await;
    ready(&mut events).await;
    for (text, reason, status, code, retryable) in [
        ("http", WeixinReason::HttpError, 503, None, false),
        ("business", WeixinReason::Rejected, 502, Some(-6), true),
        ("client", WeixinReason::Rejected, 403, Some(403), true),
    ] {
        let result = m
            .send_next_weixin_segment(OWNER, "r", Some("bot"), &source(), text)
            .await;
        assert_eq!(
            result,
            WeixinSegment::Failed {
                reason,
                retryable,
                http_status: Some(status),
                code,
                bot_account_id: Some("bot".into())
            }
        );
        assert_eq!(
            f.sent.recv().await.unwrap()["msg"]["item_list"][0]["text_item"]["text"],
            text
        );
    }
    assert_eq!(
        m.send_next_weixin_segment(OWNER, "r", None, &source(), "unknown").await,
        WeixinSegment::Unknown {
            reason: WeixinReason::Unconfirmed,
            bot_account_id: Some("bot".into())
        }
    );
    assert_eq!(
        f.sent.recv().await.unwrap()["msg"]["item_list"][0]["text_item"]["text"],
        "unknown"
    );
    assert!(f.sent.try_recv().is_err());
    assert!(events.try_recv().is_err());
    m.shutdown().await;
}

#[tokio::test]
async fn unavailable_store_never_looks_like_a_zero_watermark() {
    use aionui_channel::error::ChannelError;
    let f = Fixture::new().await;
    f.authorize("r", WX).await;
    let unbound = ChannelManager::new(
        f.repo.clone(),
        Arc::new(BroadcastEventBus::new(32)),
        [7; 32],
        mpsc::channel(16).0,
        mpsc::channel(16).0,
    );
    assert!(matches!(
        unbound.latest_context_seq(OWNER, "r").await,
        Err(ChannelError::InvalidConfig(_))
    ));
    let (manager, _) = f.manager();
    let empty = manager.latest_context_seq(OWNER, "r").await.unwrap();
    assert!(empty.authorized && !empty.running);
    assert_eq!(empty.seq, 0);
    f.store.put(OWNER, WEIXIN_CONTEXT_KEY, "invalid-context").await.unwrap();
    assert!(matches!(
        manager.latest_context_seq(OWNER, "r").await,
        Err(ChannelError::DecryptionFailed(_))
    ));
}
