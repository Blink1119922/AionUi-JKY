use super::*;
use crate::plugins::weixin::WeixinPlugin;
use crate::stream_relay::{BotInstance, ChannelSender};
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, sync::oneshot, time::timeout};

async fn ready_plugin(manager: &ChannelManager, listener: &TcpListener) -> WeixinPlugin {
    let mut plugin = WeixinPlugin::new();
    let config = serde_json::from_value(json!({"credentials": {
        "account_id": "bot", "bot_token": "test-token",
        "baseUrl": format!("http://{}", listener.local_addr().unwrap())
    }}))
    .unwrap();
    plugin
        .initialize(config, manager.callbacks_for_owner(OWNER_ID))
        .await
        .unwrap();
    plugin
}

#[tokio::test]
async fn weixin_frame_allows_removal_during_http() {
    assert_removable(Reply::Frame).await;
}

#[tokio::test]
async fn weixin_send_allows_removal_during_http() {
    assert_removable(Reply::Send).await;
}

#[tokio::test]
async fn weixin_edit_allows_removal_during_http() {
    assert_removable(Reply::Edit).await;
}

enum Reply {
    Frame,
    Send,
    Edit,
}

async fn assert_removable(reply: Reply) {
    let manager = Arc::new(make_manager().0);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut plugin = ready_plugin(&manager, &listener).await;
    plugin.start().await.unwrap();
    let key = ChannelManager::runtime_key(OWNER_ID, "weixin");
    manager.plugins.insert(key.clone(), Box::new(plugin));
    let instance = manager.weixin_instance(OWNER_ID).unwrap();

    let (tx, mut requests) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/ilink/bot/sendmessage",
        post(move |Json(body): Json<Value>| async move {
            let (release, wait) = oneshot::channel();
            tx.send((body, release)).unwrap();
            wait.await.unwrap();
            "{}"
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sender = manager.clone();
    let send = tokio::spawn(async move {
        let message = make_test_outgoing();
        match reply {
            Reply::Frame => {
                sender
                    .send_weixin_frame(OWNER_ID, "weixin", "chat", message, Some(&instance))
                    .await
            }
            Reply::Send => sender.send_message(OWNER_ID, "weixin", "chat", message).await,
            Reply::Edit => sender
                .edit_message(OWNER_ID, "weixin", "chat", "id", message)
                .await
                .map(|_| String::new()),
        }
    });
    let (body, release) = timeout(Duration::from_secs(5), requests.recv()).await.unwrap().unwrap();

    // A synchronous map write must not block the runtime or the test timeout.
    let remove = tokio::task::spawn_blocking(move || manager.plugins.remove(&key).is_some());
    let removed = timeout(Duration::from_millis(500), remove).await;
    release.send(()).unwrap();
    assert_eq!(send.await.unwrap().unwrap(), "");
    server.abort();
    assert!(removed.expect("removal blocked on in-flight HTTP").unwrap());
    assert_eq!(body["msg"]["to_user_id"], "chat");
    assert_eq!(body["msg"]["item_list"][0]["text_item"]["text"], "test");
}

#[tokio::test]
async fn weixin_frame_rejects_missing_inactive_and_replaced_instances_before_http() {
    let manager = make_manager().0;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = ChannelManager::runtime_key(OWNER_ID, "weixin");
    let plugin = ready_plugin(&manager, &listener).await;
    let expected = Arc::downgrade(&plugin.api().unwrap()) as BotInstance;
    let reject = async |instance: Option<&BotInstance>| {
        let send = manager.send_weixin_frame(OWNER_ID, "weixin", "chat", make_test_outgoing(), instance);
        tokio::select! {
            _ = listener.accept() => panic!("invalid frame reached HTTP"),
            result = send => assert!(matches!(result, Err(ChannelError::PluginNotFound(id)) if id == "weixin")),
        }
    };
    reject(Some(&expected)).await;
    manager.plugins.insert(key.clone(), Box::new(plugin));
    reject(Some(&expected)).await;
    let mut replacement = ready_plugin(&manager, &listener).await;
    replacement.start().await.unwrap();
    manager.plugins.insert(key, Box::new(replacement));
    reject(Some(&expected)).await;
    reject(None).await;
}
