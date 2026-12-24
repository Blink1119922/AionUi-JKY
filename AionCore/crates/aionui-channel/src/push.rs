//! One step of article delivery. No retry policy, article storage or platform
//! credentials cross the application boundary.
pub use crate::contexts::PushRecord;
use crate::{error::ChannelError, manager::ChannelManager};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeixinReason {
    Rejected,
    HttpError,
    NotRunning,
    Unreachable,
    NoContext,
    Unauthorized,
    BotChanged,
    NoText,
    Unconfirmed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WeixinSegment {
    Accepted {
        consumed_bytes: usize,
        bot_account_id: String,
    },
    Failed {
        reason: WeixinReason,
        retryable: bool,
        http_status: Option<u16>,
        code: Option<i64>,
        bot_account_id: Option<String>,
    },
    Unknown {
        reason: WeixinReason,
        bot_account_id: Option<String>,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct WeixinContext {
    pub authorized: bool,
    pub running: bool,
    pub disabled: bool,
    pub bot_account_id: Option<String>,
    /// Last authorized inbound, including the durable watermark before restore.
    pub seq: u64,
}

struct Recipient {
    status: WeixinContext,
    #[cfg(feature = "weixin")]
    target: Option<(
        String,
        crate::contexts::Credential,
        std::sync::Arc<crate::plugins::weixin::api::WeixinApi>,
    )>,
}

impl ChannelManager {
    pub async fn settle_weixin_pushes(&self, owner: &str) -> Result<(), ChannelError> {
        self.contexts.settle(owner).await
    }

    async fn recipient(
        &self,
        owner: &str,
        id: Option<&str>,
    ) -> Result<Option<aionui_db::models::AssistantUserRow>, ChannelError> {
        let mut rows = self
            .repo
            .get_all_users(owner)
            .await?
            .into_iter()
            .filter(|r| r.platform_type == "weixin" && id.is_none_or(|id| r.id == id));
        let first = rows.next();
        Ok(first.filter(|_| rows.next().is_none()))
    }

    pub async fn resolve_weixin_recipient(&self, owner: &str, user_id: Option<&str>) -> Result<String, ChannelError> {
        self.recipient(owner, user_id)
            .await?
            .map(|r| r.id)
            .ok_or_else(|| ChannelError::InvalidConfig("Select exactly one authorized WeChat user".into()))
    }

    async fn snapshot(&self, owner: &str, row_id: &str) -> Result<Recipient, ChannelError> {
        let _guard = self.weixin_lifecycle.lock().await;
        let user = self.recipient(owner, Some(row_id)).await?;
        let disabled = self.repo.get_plugin(owner, "weixin").await?.is_some_and(|r| !r.enabled);
        let mut envelope = self.contexts.load(owner).await?;
        let mut status = WeixinContext {
            authorized: user.is_some(),
            disabled,
            bot_account_id: (!envelope.bot_account_id.is_empty()).then(|| envelope.bot_account_id.clone()),
            ..Default::default()
        };
        #[cfg(feature = "weixin")]
        let api = self.weixin_api(owner).map(|(bot, api)| {
            status.running = !disabled;
            status.bot_account_id = Some(bot);
            api
        });
        let credential = user.and_then(|u| {
            let wx = u.platform_user_id;
            let credential = envelope.users.remove(&wx)?;
            if credential.token.is_empty() || status.bot_account_id.as_ref() != Some(&envelope.bot_account_id) {
                return None;
            }
            status.seq = credential.seq;
            Some((wx, credential))
        });
        #[cfg(not(feature = "weixin"))]
        drop(credential);
        Ok(Recipient {
            status,
            #[cfg(feature = "weixin")]
            target: credential.zip(api).map(|((wx, credential), api)| (wx, credential, api)),
        })
    }

    /// A zero is meaningful only after a successful read. During startup the
    /// bridge must register that watermark before allowing the first poll.
    pub async fn latest_context_seq(&self, owner: &str, user_row_id: &str) -> Result<WeixinContext, ChannelError> {
        if self.contexts.store.is_none() {
            return Err(ChannelError::InvalidConfig(
                "WeChat context store is not connected".into(),
            ));
        }
        Ok(self.snapshot(owner, user_row_id).await?.status)
    }

    /// Re-check owner, row, live bot and token for every segment. Never hold
    /// a map reference or lifecycle guard across the HTTP request.
    pub async fn send_next_weixin_segment(
        &self,
        owner: &str,
        user_row_id: &str,
        expected_bot: Option<&str>,
        article: &aionui_conversation::stream_relay::FinalArticleRef,
        remaining_text: &str,
    ) -> WeixinSegment {
        use WeixinReason::*;
        let Ok(recipient) = self.snapshot(owner, user_row_id).await else {
            return WeixinSegment::Unknown {
                reason: Unconfirmed,
                bot_account_id: expected_bot.map(str::to_owned),
            };
        };
        let status = recipient.status;
        let bot = status.bot_account_id;
        let failed = |reason, http_status, code| WeixinSegment::Failed {
            reason,
            retryable: matches!(reason, Rejected | Unreachable | NoContext | NotRunning) && !status.disabled,
            http_status,
            code,
            bot_account_id: bot.clone(),
        };
        if !status.authorized {
            return failed(Unauthorized, None, None);
        }
        if expected_bot
            .zip(bot.as_deref())
            .is_some_and(|(want, current)| want != current)
        {
            return failed(BotChanged, None, None);
        }
        if !status.running {
            return failed(NotRunning, None, None);
        }
        if remaining_text.is_empty() {
            return failed(NoText, None, None);
        }
        #[cfg(not(feature = "weixin"))]
        {
            let _ = article;
            failed(NotRunning, None, None)
        }
        #[cfg(feature = "weixin")]
        {
            let Some((wx, credential, api)) = recipient.target else {
                return failed(NoContext, None, None);
            };
            match api.send_segment(&wx, remaining_text, &credential.token).await {
                Ok(sent) => {
                    let consumed_bytes = sent.consumed_bytes;
                    let complete = (consumed_bytes == remaining_text.len()).then(aionui_common::now_ms);
                    let bot_account_id = bot.expect("running bot");
                    let part = crate::contexts::PushPart {
                        ids: sent.ids,
                        head: crate::quote::normalize(&remaining_text[..consumed_bytes])
                            .chars()
                            .take(32)
                            .collect(),
                    };
                    let port = crate::contexts::ChatContextPort {
                        owner: owner.into(),
                        bot: bot_account_id.clone(),
                        repo: self.repo.clone(),
                        contexts: self.contexts.clone(),
                    };
                    if port.log_push(&wx, user_row_id, article, part, complete).await.is_err() {
                        tracing::warn!("could not save accepted WeChat segment for reply routing");
                    }
                    WeixinSegment::Accepted {
                        consumed_bytes,
                        bot_account_id,
                    }
                }
                Err(ChannelError::Rejected { status, code }) => failed(Rejected, Some(status), Some(code)),
                Err(ChannelError::HttpError { status }) => failed(HttpError, Some(status), None),
                Err(ChannelError::Unreachable) => failed(Unreachable, None, None),
                Err(ChannelError::InvalidConfig(_)) => failed(NoContext, None, None),
                Err(_) => WeixinSegment::Unknown {
                    reason: Unconfirmed,
                    bot_account_id: bot,
                },
            }
        }
    }
}
