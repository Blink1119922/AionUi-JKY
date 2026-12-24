use std::sync::Arc;
use std::time::{Duration, Instant};

use aionui_ai_agent::AgentStreamEvent;
use async_trait::async_trait;
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

use crate::error::ChannelError;
use crate::formatter::format_text_for_platform;
use crate::message_service::{ChannelMessageService, StreamAction};
use crate::types::{OutgoingMessageType, PluginType, UnifiedOutgoingMessage};

pub type BotInstance = std::sync::Weak<dyn std::any::Any + Send + Sync>;

pub(crate) struct Binding {
    pub sessions: Arc<crate::session::SessionManager>,
    pub generation: std::sync::Weak<()>,
    pub id: String,
    pub conversation: Option<String>,
}

/// Configuration for a stream relay session.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub owner_user_id: String,
    pub platform: PluginType,
    pub plugin_id: String,
    pub chat_id: String,
    pub throttle_ms: u64,
}

/// Per-platform minimum interval between streaming `edit_message` calls.
///
/// Slack's `chat.update` is rate-limited more aggressively than the other
/// editable platforms, so it uses a larger interval; Telegram/Lark/DingTalk
/// keep the original 500 ms cadence.
pub fn throttle_ms_for_platform(platform: PluginType) -> u64 {
    match platform {
        PluginType::Slack => 1200,
        PluginType::Discord => 1000,
        _ => 500,
    }
}

/// Abstraction for sending/editing messages through a channel plugin.
///
/// Decouples ChannelStreamRelay from ChannelManager for testability.
#[async_trait]
pub trait ChannelSender: Send + Sync {
    async fn weixin_pushes(&self, _owner: &str, _chat: &str) -> Result<Vec<crate::push::PushRecord>, ChannelError> {
        Ok(Vec::new())
    }
    fn weixin_instance(&self, _owner: &str) -> Option<BotInstance> {
        None
    }
    async fn send_weixin_frame(
        &self,
        owner: &str,
        plugin: &str,
        chat: &str,
        message: UnifiedOutgoingMessage,
        instance: Option<&BotInstance>,
    ) -> Result<String, ChannelError> {
        if let Some(expected) = instance
            && !self.weixin_instance(owner).is_some_and(|live| live.ptr_eq(expected))
        {
            return Err(ChannelError::PluginNotFound("weixin".into()));
        }
        self.send_message(owner, plugin, chat, message).await
    }
    async fn send_message(
        &self,
        owner_user_id: &str,
        plugin_id: &str,
        chat_id: &str,
        message: UnifiedOutgoingMessage,
    ) -> Result<String, ChannelError>;

    async fn edit_message(
        &self,
        owner_user_id: &str,
        plugin_id: &str,
        chat_id: &str,
        message_id: &str,
        message: UnifiedOutgoingMessage,
    ) -> Result<(), ChannelError>;
}

/// Relays agent stream events to an IM platform.
///
/// Responsibilities:
/// - Send "Thinking..." placeholder on start
/// - Accumulate text, throttled editMessage every N ms
/// - Send final message with action buttons on Finish
/// - Send error message on Error
pub struct ChannelStreamRelay {
    config: RelayConfig,
    sender: Arc<dyn ChannelSender>,
    pub(crate) binding: Option<Binding>,
    pub(crate) instance: Option<BotInstance>,
}

impl ChannelStreamRelay {
    pub fn new(config: RelayConfig, sender: Arc<dyn ChannelSender>) -> Self {
        let instance = (config.platform == PluginType::Weixin)
            .then(|| sender.weixin_instance(&config.owner_user_id))
            .flatten();
        Self {
            config,
            sender,
            binding: None,
            instance,
        }
    }

    /// Run the relay loop until the agent stream ends.
    pub async fn run(self, rx: broadcast::Receiver<AgentStreamEvent>) {
        if is_weixin_platform(self.config.platform) {
            self.run_weixin(rx).await;
        } else {
            self.run_editable(rx).await;
        }
    }

    async fn send_weixin(&self, message: UnifiedOutgoingMessage) {
        if let Some(b) = &self.binding {
            let Ok(Some(row)) = b.sessions.get_session_by_id(&self.config.owner_user_id, &b.id).await else {
                return;
            };
            if row.conversation_id != b.conversation || b.generation.upgrade().is_none() {
                return;
            }
        }
        crate::error::report_chat(
            self.sender
                .send_weixin_frame(
                    &self.config.owner_user_id,
                    &self.config.plugin_id,
                    &self.config.chat_id,
                    message,
                    self.instance.as_ref(),
                )
                .await,
        );
    }

    /// WeChat-specific relay: no edit support, accumulate text then send once.
    async fn run_weixin(self, mut rx: broadcast::Receiver<AgentStreamEvent>) {
        let mut text_buffer = String::new();
        let mut prompted = false;
        let mut has_content = false;

        loop {
            match rx.recv().await {
                Ok(AgentStreamEvent::Permission(_) | AgentStreamEvent::AcpPermission(_) | AgentStreamEvent::Ask(_)) => {
                    if !prompted {
                        prompted = true;
                        self.send_weixin(ChannelMessageService::build_streaming_message(
                            "需要在 AionUi 桌面端确认或回答，完成后将继续。",
                        ))
                        .await;
                    }
                }
                Ok(event) => match ChannelMessageService::process_stream_event(&event) {
                    Some(StreamAction::AppendText(chunk)) => {
                        text_buffer.push_str(&chunk);
                        has_content = true;
                    }
                    Some(StreamAction::Thinking(_)) => {}
                    Some(StreamAction::ToolCall { .. }) if has_content && !text_buffer.trim().is_empty() => {
                        let formatted = format_text_for_platform(&text_buffer, self.config.platform);
                        let flush_msg = ChannelMessageService::build_streaming_message(&formatted);
                        self.send_weixin(flush_msg).await;
                        text_buffer.clear();
                        has_content = false;
                    }
                    Some(StreamAction::ToolCall { .. }) => {}
                    Some(StreamAction::Finish) => {
                        if has_content && !text_buffer.trim().is_empty() {
                            let formatted = format_text_for_platform(&text_buffer, self.config.platform);
                            let final_msg = ChannelMessageService::build_final_message(&formatted);
                            self.send_weixin(final_msg).await;
                        }
                        info!(
                            plugin_id = %self.config.plugin_id,

                            text_len = text_buffer.len(),
                            "channel stream relay finished (weixin)"
                        );
                        break;
                    }
                    Some(StreamAction::Error(_)) => {
                        let error_msg = ChannelMessageService::build_streaming_message("处理消息时出错，请稍后重试。");
                        self.send_weixin(error_msg).await;
                        break;
                    }
                    None => {}
                },
                Err(broadcast::error::RecvError::Closed) => {
                    if has_content && !text_buffer.trim().is_empty() {
                        let formatted = format_text_for_platform(&text_buffer, self.config.platform);
                        let final_msg = ChannelMessageService::build_final_message(&formatted);
                        self.send_weixin(final_msg).await;
                    }
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(lagged = n, "channel stream relay lagged (weixin)");
                }
            }
        }

        debug!(
            plugin_id = %self.config.plugin_id,

            "channel stream relay exited (weixin)"
        );
    }

    /// Standard relay for platforms that support edit (Telegram, Lark, DingTalk).
    async fn run_editable(self, mut rx: broadcast::Receiver<AgentStreamEvent>) {
        let throttle = Duration::from_millis(self.config.throttle_ms);

        let thinking_msg = ChannelMessageService::build_thinking_message();
        let thinking_msg_id = match self
            .sender
            .send_message(
                &self.config.owner_user_id,
                &self.config.plugin_id,
                &self.config.chat_id,
                thinking_msg,
            )
            .await
        {
            Ok(id) => id,
            Err(e) => {
                error!(error = %e, "failed to send thinking message");
                return;
            }
        };

        let mut text_buffer = String::new();
        let mut last_edit = Instant::now() - throttle;
        let mut has_content = false;

        loop {
            match rx.recv().await {
                Ok(event) => match ChannelMessageService::process_stream_event(&event) {
                    Some(StreamAction::AppendText(chunk)) => {
                        text_buffer.push_str(&chunk);
                        has_content = true;
                        if last_edit.elapsed() >= throttle {
                            let formatted = format_text_for_platform(&text_buffer, self.config.platform);
                            let msg = ChannelMessageService::build_streaming_message(&formatted);
                            let _ = self
                                .sender
                                .edit_message(
                                    &self.config.owner_user_id,
                                    &self.config.plugin_id,
                                    &self.config.chat_id,
                                    &thinking_msg_id,
                                    msg,
                                )
                                .await;
                            last_edit = Instant::now();
                        }
                    }
                    Some(StreamAction::Thinking(_)) => {}
                    Some(StreamAction::ToolCall { name, .. }) => {
                        let msg = ChannelMessageService::build_streaming_message(&format!("\u{23f3} {name}..."));
                        let _ = self
                            .sender
                            .edit_message(
                                &self.config.owner_user_id,
                                &self.config.plugin_id,
                                &self.config.chat_id,
                                &thinking_msg_id,
                                msg,
                            )
                            .await;
                    }
                    Some(StreamAction::Finish) => {
                        self.send_final_edit(&text_buffer, has_content, &thinking_msg_id).await;
                        info!(
                            plugin_id = %self.config.plugin_id,
                            chat_id = %self.config.chat_id,
                            text_len = text_buffer.len(),
                            "channel stream relay finished"
                        );
                        break;
                    }
                    Some(StreamAction::Error(msg)) => {
                        let error_msg = UnifiedOutgoingMessage {
                            message_type: OutgoingMessageType::Text,
                            text: Some(format!("\u{274c} {msg}")),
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
                        let _ = self
                            .sender
                            .edit_message(
                                &self.config.owner_user_id,
                                &self.config.plugin_id,
                                &self.config.chat_id,
                                &thinking_msg_id,
                                error_msg,
                            )
                            .await;
                        break;
                    }
                    None => {}
                },
                Err(broadcast::error::RecvError::Closed) => {
                    warn!("channel stream relay: broadcast closed without terminal event");
                    self.send_final_edit(&text_buffer, has_content, &thinking_msg_id).await;
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(lagged = n, "channel stream relay lagged");
                }
            }
        }

        debug!(
            plugin_id = %self.config.plugin_id,
            chat_id = %self.config.chat_id,
            "channel stream relay exited"
        );
    }

    async fn send_final_edit(&self, text_buffer: &str, has_content: bool, msg_id: &str) {
        if has_content {
            let formatted = format_text_for_platform(text_buffer, self.config.platform);
            let final_msg = ChannelMessageService::build_final_message(&formatted);
            let _ = self
                .sender
                .edit_message(
                    &self.config.owner_user_id,
                    &self.config.plugin_id,
                    &self.config.chat_id,
                    msg_id,
                    final_msg,
                )
                .await;
        }
    }
}

/// WeChat / WeCom channels cannot edit messages in place — each reply must be
/// a new send. The relay uses this predicate to flush pending assistant text
/// before rendering silent/non-text events (tool calls etc.) to avoid either
/// overwriting it with a tool-status indicator or deferring it until Finish.
fn is_weixin_platform(platform: PluginType) -> bool {
    matches!(platform, PluginType::Weixin)
}

// ── Test helpers (pub so integration tests can use them) ─────────

/// Records send/edit calls for test assertions.
pub struct MessageRecorder {
    sends: std::sync::Mutex<Vec<UnifiedOutgoingMessage>>,
    edits: std::sync::Mutex<Vec<UnifiedOutgoingMessage>>,
}

impl MessageRecorder {
    pub fn new() -> Self {
        Self {
            sends: std::sync::Mutex::new(Vec::new()),
            edits: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn take_sends(&self) -> Vec<UnifiedOutgoingMessage> {
        std::mem::take(&mut self.sends.lock().unwrap())
    }

    pub fn take_edits(&self) -> Vec<UnifiedOutgoingMessage> {
        std::mem::take(&mut self.edits.lock().unwrap())
    }
}

impl Default for MessageRecorder {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelSender for MessageRecorder {
    async fn send_message(
        &self,
        _owner_user_id: &str,
        _plugin_id: &str,
        _chat_id: &str,
        message: UnifiedOutgoingMessage,
    ) -> Result<String, ChannelError> {
        self.sends.lock().unwrap().push(message);
        Ok("msg-1".into())
    }

    async fn edit_message(
        &self,
        _owner_user_id: &str,
        _plugin_id: &str,
        _chat_id: &str,
        _message_id: &str,
        message: UnifiedOutgoingMessage,
    ) -> Result<(), ChannelError> {
        self.edits.lock().unwrap().push(message);
        Ok(())
    }
}

#[tokio::test]
async fn weixin_drops_frames_after_rebind_even_when_original_window_is_selected_again() {
    use aionui_db::{IChannelRepository, SqliteChannelRepository, models::AssistantUserRow};
    let owner = "system_default_user";
    let db = aionui_db::init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteChannelRepository::new(db.pool().clone()));
    repo.create_user(
        owner,
        &AssistantUserRow {
            id: "user".into(),
            owner_user_id: owner.into(),
            platform_user_id: "chat".into(),
            platform_type: "weixin".into(),
            display_name: None,
            authorized_at: 1,
            last_active: None,
            session_id: None,
        },
    )
    .await
    .unwrap();
    for id in ["desktop", "other"] {
        sqlx::query("INSERT INTO conversations (id,user_id,name,type,extra,created_at,updated_at) VALUES (?,?,'test','acp','{}',1,1)")
        .bind(id).bind(owner).execute(db.pool()).await.unwrap();
    }
    let sessions = Arc::new(crate::session::SessionManager::new(repo));
    let row = sessions
        .replace_binding(owner, "user", "chat", "desktop")
        .await
        .unwrap();
    let recorder = Arc::new(MessageRecorder::new());
    let relay = || {
        let mut relay = ChannelStreamRelay::new(
            RelayConfig {
                owner_user_id: owner.into(),
                platform: PluginType::Weixin,
                plugin_id: "weixin".into(),
                chat_id: "chat".into(),
                throttle_ms: 10,
            },
            recorder.clone(),
        );
        relay.binding = Some(Binding {
            sessions: sessions.clone(),
            generation: sessions.generation(&row.id),
            id: row.id.clone(),
            conversation: row.conversation_id.clone(),
        });
        relay
    };
    let (tx, _) = broadcast::channel(8);
    let frame = || AgentStreamEvent::Ask(serde_json::json!("secret"));
    let old = relay();
    sessions.replace_binding(owner, "user", "chat", "other").await.unwrap();
    sessions
        .replace_binding(owner, "user", "chat", "desktop")
        .await
        .unwrap();
    let mut disabled = relay();
    let api = Arc::new(());
    disabled.instance = Some(Arc::downgrade(&api) as BotInstance);
    for (r, count) in [(old, 0), (disabled, 0), (relay(), 1)] {
        let rx = tx.subscribe();
        tx.send(frame()).unwrap();
        tx.send(AgentStreamEvent::Finish(Default::default())).unwrap();
        r.run(rx).await;
        assert_eq!(recorder.take_sends().len(), count);
    }
}
