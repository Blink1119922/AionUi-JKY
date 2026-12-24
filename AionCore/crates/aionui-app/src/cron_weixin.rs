//! Application bridge. The channel owns credentials and cron owns retries.
use aionui_channel::{
    error::ChannelError,
    manager::ChannelManager,
    push::{WeixinReason, WeixinSegment},
};
use aionui_cron::{
    delivery::{
        DeliveryFailureReason as Reason, DeliveryPort, DeliveryPortError as Error, ResolvedWeixinRecipient,
        WeixinContextState, WeixinSegmentOutcome as Outcome,
    },
    service::CronService,
};
use std::sync::Arc;

struct WeixinPort {
    manager: Arc<ChannelManager>,
    repo: Arc<dyn aionui_db::IChannelRepository>,
}

pub(crate) fn connect(cron: &Arc<CronService>, channel: &aionui_channel::ChannelRouterState) {
    cron.connect_delivery(Arc::new(WeixinPort {
        manager: channel.manager.clone(),
        repo: channel.repo.clone(),
    }));
    let cron = Arc::downgrade(cron);
    channel.manager.on_push_ready(move |owner| {
        if let Some(cron) = cron.upgrade() {
            tokio::spawn(async move { cron.redeliver(&owner).await });
        }
    });
}

fn reason(value: WeixinReason) -> Reason {
    match value {
        WeixinReason::Rejected => Reason::Rejected,
        WeixinReason::HttpError => Reason::HttpError,
        WeixinReason::NotRunning => Reason::NotRunning,
        WeixinReason::Unreachable => Reason::Unreachable,
        WeixinReason::NoContext => Reason::NoContext,
        WeixinReason::Unauthorized => Reason::Unauthorized,
        WeixinReason::BotChanged => Reason::BotChanged,
        WeixinReason::NoText => Reason::NoText,
        WeixinReason::Unconfirmed => Reason::Unconfirmed,
    }
}

#[async_trait::async_trait]
impl DeliveryPort for WeixinPort {
    async fn resolve_weixin_recipient(
        &self,
        owner: &str,
        requested: Option<&str>,
    ) -> Result<ResolvedWeixinRecipient, Error> {
        // Implicit binding requires exactly one authorized Weixin row.
        let user_row_id = if let Some(id) = requested {
            id.to_owned()
        } else {
            let mut rows = self
                .repo
                .get_all_users(owner)
                .await
                .map_err(|_| Error::Unavailable)?
                .into_iter()
                .filter(|r| r.platform_type == "weixin");
            let row = rows.next().ok_or(Error::NoRecipient)?;
            if rows.next().is_some() {
                return Err(Error::MultipleRecipients);
            }
            row.id
        };
        let state = self.weixin_context_state(owner, &user_row_id).await?;
        if !state.authorized {
            return Err(Error::Unauthorized);
        }
        Ok(ResolvedWeixinRecipient { user_row_id })
    }

    async fn is_weixin_recipient_authorized(&self, owner: &str, user: &str) -> Result<bool, Error> {
        match self.manager.resolve_weixin_recipient(owner, Some(user)).await {
            Ok(_) => Ok(true),
            Err(ChannelError::InvalidConfig(_)) => Ok(false),
            Err(_) => Err(Error::Unavailable),
        }
    }

    async fn weixin_context_state(&self, owner: &str, user: &str) -> Result<WeixinContextState, Error> {
        let state = self
            .manager
            .latest_context_seq(owner, user)
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok(WeixinContextState {
            authorized: state.authorized,
            disabled: state.disabled,
            running: state.running,
            bot_account_id: state.bot_account_id,
            seq: state.seq,
        })
    }

    async fn send_next_weixin_segment(
        &self,
        owner: &str,
        user: &str,
        bot: Option<&str>,
        article: &aionui_conversation::stream_relay::FinalArticleRef,
        text: &str,
    ) -> Outcome {
        match self
            .manager
            .send_next_weixin_segment(owner, user, bot, article, text)
            .await
        {
            WeixinSegment::Accepted {
                consumed_bytes,
                bot_account_id,
            } => Outcome::Accepted {
                consumed_bytes,
                bot_account_id,
            },
            WeixinSegment::Failed {
                reason: r,
                retryable,
                http_status,
                code,
                bot_account_id,
            } => Outcome::Failed {
                reason: reason(r),
                retryable,
                http_status,
                code,
                bot_account_id,
            },
            WeixinSegment::Unknown {
                reason: r,
                bot_account_id,
            } => Outcome::Unknown {
                reason: reason(r),
                bot_account_id,
            },
        }
    }
}
