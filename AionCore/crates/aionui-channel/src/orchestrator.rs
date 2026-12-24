use crate::types::PluginType;
use crate::windows::{ChatWindows, Plan};
use dashmap::{DashMap, mapref::entry::Entry};
use std::collections::VecDeque;
use std::sync::Arc;

type ChatQueues = DashMap<(Option<String>, String), VecDeque<UnifiedIncomingMessage>>;

use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::action::{ActionExecutor, MessageResult};
use crate::message_service::ChannelMessageService;
use crate::session::SessionManager;
use crate::stream_relay::{ChannelSender, ChannelStreamRelay, RelayConfig, throttle_ms_for_platform};
use crate::types::{ActionBehavior, OutgoingMessageType, UnifiedIncomingMessage, UnifiedOutgoingMessage};

/// Orchestrates the full channel message lifecycle.
///
/// Consumes incoming IM messages from `message_rx` and tool confirmation
/// callbacks from `confirm_rx`, driving the pipeline:
/// 1. ActionExecutor routing (auth → action/AI dispatch)
/// 2. For Dispatched: send_to_agent + spawn ChannelStreamRelay
/// 3. For Action: reply via plugin
/// 4. Forward tool confirmations to the agent
pub struct ChannelOrchestrator {
    action_executor: Arc<ActionExecutor>,
    message_service: Arc<ChannelMessageService>,
    session_manager: Arc<SessionManager>,
    sender: Arc<dyn ChannelSender>,
}

impl ChannelOrchestrator {
    pub fn new(
        action_executor: Arc<ActionExecutor>,
        message_service: Arc<ChannelMessageService>,
        session_manager: Arc<SessionManager>,
        sender: Arc<dyn ChannelSender>,
    ) -> Self {
        Self {
            action_executor,
            message_service,
            session_manager,
            sender,
        }
    }

    /// Start the message loop. Runs until both channels close.
    pub async fn run(
        self,
        mut message_rx: mpsc::Receiver<UnifiedIncomingMessage>,
        mut confirm_rx: mpsc::Receiver<(String, String)>,
    ) {
        info!("ChannelOrchestrator started");

        let this = Arc::new(self);
        let queues = Arc::new(ChatQueues::new());
        loop {
            tokio::select! {
                Some(msg) = message_rx.recv() => {
                    if msg.platform==PluginType::Weixin {
                        this.enqueue(&queues,msg);
                    } else {
                        tokio::spawn(this.clone().handle_message(msg));
                    }
                }
                Some((call_id, value)) = confirm_rx.recv() => {
                    handle_confirm(&call_id, &value);
                }
                else => break,
            }
        }

        info!("ChannelOrchestrator stopped (channels closed)");
    }

    // Insert synchronously in receive order. Only the first arrival starts a worker.
    // Removing an empty queue and registering a new one use the same entry lock.
    fn enqueue(self: &Arc<Self>, queues: &Arc<ChatQueues>, msg: UnifiedIncomingMessage) {
        let key = (
            msg.owner_user_id
                .clone()
                .or_else(|| self.action_executor.owner_user_id().map(str::to_owned)),
            msg.chat_id.clone(),
        );
        match queues.entry(key.clone()) {
            Entry::Occupied(mut q) => {
                q.get_mut().push_back(msg);
                return;
            }
            Entry::Vacant(q) => {
                q.insert(VecDeque::new());
            }
        }
        let queues = queues.clone();
        let this = self.clone();
        tokio::spawn(async move {
            let mut next = msg;
            loop {
                this.clone().handle_message(next).await;
                next = match queues.entry(key.clone()) {
                    Entry::Occupied(mut q) => match q.get_mut().pop_front() {
                        Some(msg) => msg,
                        None => {
                            q.remove();
                            return;
                        }
                    },
                    Entry::Vacant(_) => return,
                };
            }
        });
    }

    async fn handle_message(self: Arc<Self>, msg: UnifiedIncomingMessage) {
        let platform = msg.platform;
        let chat_id = msg.chat_id.clone();
        let plugin_id = platform.to_string();
        let text = msg.content.text.clone();
        let message_owner_user_id = msg
            .owner_user_id
            .clone()
            .or_else(|| self.action_executor.owner_user_id().map(ToOwned::to_owned));

        let executor = Arc::clone(&self.action_executor);
        let msg_svc = Arc::clone(&self.message_service);
        let session_mgr = Arc::clone(&self.session_manager);
        let sender = Arc::clone(&self.sender);

        match executor.handle_incoming_message(&msg).await {
            Ok(MessageResult::WeixinWindow {
                owner_user_id,
                internal_user_id,
            }) => {
                let instance = sender.weixin_instance(&owner_user_id);
                let windows = ChatWindows {
                    sessions: &session_mgr,
                    messages: &msg_svc,
                    sender: sender.as_ref(),
                };
                let plan = windows
                    .resolve(&owner_user_id, &internal_user_id, &msg)
                    .await
                    .unwrap_or_else(|_| {
                        warn!("WeChat window resolution failed");
                        Plan::reply("窗口操作失败，原绑定未更改，请稍后重试。")
                    });
                let binding = plan.send.as_ref().map(|(s, _)| crate::stream_relay::Binding {
                    sessions: session_mgr.clone(),
                    generation: session_mgr.generation(&s.id),
                    id: s.id.clone(),
                    conversation: s.conversation_id.clone(),
                });
                // Capture the selected window. Never reload the mutable chat binding after spawning.
                tokio::spawn(async move {
                    if let Some(text) = plan.notice {
                        crate::error::report_chat(
                            sender
                                .send_weixin_frame(
                                    &owner_user_id,
                                    &plugin_id,
                                    &chat_id,
                                    ChannelMessageService::build_streaming_message(&text),
                                    instance.as_ref(),
                                )
                                .await,
                        );
                    }
                    if let Some((session, body)) = plan.send {
                        send_bound(
                            &msg_svc,
                            &session_mgr,
                            &sender,
                            &owner_user_id,
                            session,
                            &body,
                            platform,
                            &plugin_id,
                            &chat_id,
                            binding,
                            instance,
                        )
                        .await;
                    }
                });
            }
            Ok(MessageResult::Action(response)) => {
                if let Some(owner_user_id) = message_owner_user_id.as_deref() {
                    send_action_response(&sender, owner_user_id, &plugin_id, &chat_id, &response).await;
                } else {
                    warn!("dropping channel action response without owner user");
                }
            }
            Ok(MessageResult::Dispatched {
                owner_user_id,
                session_id,
                ..
            }) => {
                handle_dispatched(
                    &msg_svc,
                    &session_mgr,
                    &sender,
                    &owner_user_id,
                    &session_id,
                    &text,
                    platform,
                    &plugin_id,
                    &chat_id,
                )
                .await;
            }
            Ok(MessageResult::AlreadyProcessing) => {
                info!("message ignored: already processing");
            }
            Err(e) => {
                error!(error = %e, "failed to handle incoming message");
            }
        }
    }
}

async fn send_action_response(
    sender: &Arc<dyn ChannelSender>,
    owner_user_id: &str,
    plugin_id: &str,
    chat_id: &str,
    response: &crate::types::ActionResponse,
) {
    if let Some(text) = &response.text {
        let outgoing = UnifiedOutgoingMessage {
            message_type: OutgoingMessageType::Text,
            text: Some(text.clone()),
            parse_mode: response.parse_mode,
            buttons: response.buttons.clone(),
            keyboard: response.keyboard.clone(),
            image_url: None,
            file_url: None,
            file_name: None,
            media_actions: None,
            reply_to_message_id: None,
            silent: None,
        };

        match response.behavior {
            ActionBehavior::Edit => {
                if let Some(ref edit_id) = response.edit_message_id {
                    crate::error::report_chat(
                        sender
                            .edit_message(owner_user_id, plugin_id, chat_id, edit_id, outgoing)
                            .await,
                    );
                }
            }
            _ => {
                crate::error::report_chat(sender.send_message(owner_user_id, plugin_id, chat_id, outgoing).await);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_dispatched(
    msg_svc: &Arc<ChannelMessageService>,
    session_mgr: &Arc<SessionManager>,
    sender: &Arc<dyn ChannelSender>,
    owner_user_id: &str,
    session_id: &str,
    text: &str,
    platform: crate::types::PluginType,
    plugin_id: &str,
    chat_id: &str,
) {
    let session = match session_mgr.get_session_by_id(owner_user_id, session_id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            warn!(session_id = %session_id, "session not found after dispatch");
            return;
        }
        Err(e) => {
            error!(error = %e, "failed to get session");
            return;
        }
    };

    send_bound(
        msg_svc,
        session_mgr,
        sender,
        owner_user_id,
        session,
        text,
        platform,
        plugin_id,
        chat_id,
        None,
        None,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn send_bound(
    msg_svc: &Arc<ChannelMessageService>,
    session_mgr: &Arc<SessionManager>,
    sender: &Arc<dyn ChannelSender>,
    owner_user_id: &str,
    session: aionui_db::models::AssistantSessionRow,
    text: &str,
    platform: PluginType,
    plugin_id: &str,
    chat_id: &str,
    binding: Option<crate::stream_relay::Binding>,
    instance: Option<crate::stream_relay::BotInstance>,
) {
    let send_result = match msg_svc.send_to_agent(owner_user_id, &session, text, platform).await {
        Ok(r) => r,
        Err(e) => {
            if platform == PluginType::Weixin {
                warn!("WeChat agent dispatch failed");
                use crate::error::ChannelError::*;
                let safe = match e {
                    WindowForbidden | WindowDeleted | WindowBusy | WindowPending => e.to_string(),
                    _ => "消息发送失败，窗口已保留，请稍后重试。".to_owned(),
                };
                let reply = ChannelMessageService::build_streaming_message(&safe);
                crate::error::report_chat(
                    sender
                        .send_weixin_frame(owner_user_id, plugin_id, chat_id, reply, instance.as_ref())
                        .await,
                );
                return;
            }
            error!(error = %e, "failed to send to agent");
            let err_msg = UnifiedOutgoingMessage {
                message_type: OutgoingMessageType::Text,
                text: Some(format!("\u{274c} Failed to process: {e}")),
                parse_mode: None,
                buttons: None,
                keyboard: None,
                image_url: None,
                file_url: None,
                file_name: None,
                media_actions: None,
                reply_to_message_id: None,
                silent: None,
            };
            crate::error::report_chat(sender.send_message(owner_user_id, plugin_id, chat_id, err_msg).await);
            return;
        }
    };

    // Bind conversation to session if newly created
    if session.conversation_id.is_none()
        && let Err(e) = session_mgr
            .bind_conversation(owner_user_id, &session.id, &send_result.conversation_id)
            .await
    {
        warn!(error = %e, "failed to bind conversation to session");
    }

    // Spawn stream relay if we got a subscription
    if let Some(rx) = send_result.stream_rx {
        let relay_config = RelayConfig {
            owner_user_id: owner_user_id.to_owned(),
            platform,
            plugin_id: plugin_id.to_owned(),
            chat_id: chat_id.to_owned(),
            throttle_ms: throttle_ms_for_platform(platform),
        };
        let mut relay = ChannelStreamRelay::new(relay_config, Arc::clone(sender));
        if binding.is_some() {
            relay.binding = binding;
            relay.instance = instance;
        }
        tokio::spawn(relay.run(rx));
    } else {
        warn!(
            conversation_id = %send_result.conversation_id,
            "no agent task for stream subscription"
        );
    }
}

/// Forward a tool confirmation callback to the active agent.
fn handle_confirm(call_id: &str, value: &str) {
    // Channel conversations use yoloMode which auto-approves everything,
    // so this path is rarely hit. When needed, we can add a
    // call_id→conversation_id lookup via IWorkerTaskManager.
    info!(call_id = %call_id, value = %value, "forwarding tool confirmation");
}
