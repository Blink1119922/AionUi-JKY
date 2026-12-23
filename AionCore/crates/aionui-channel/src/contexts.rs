//! Durable WeChat capabilities. The outer ServerPrefStore envelope binds the
//! owner, key, purpose and version. Only the channel sees the inner tokens.
use std::{collections::HashMap, fmt, sync::OnceLock};

use aionui_db::{ServerPrefStore, WEIXIN_CONTEXT_KEY};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
#[cfg(feature = "weixin")]
use {aionui_common::now_ms, aionui_db::IChannelRepository, std::sync::Arc};

use crate::error::ChannelError;

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Envelope {
    pub bot_account_id: String,
    seq: u64,
    pub users: HashMap<String, Credential>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Credential {
    pub token: String,
    at_ms: i64,
    pub seq: u64,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}
impl fmt::Debug for Envelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

type Ready = Box<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Contexts {
    pub store: Option<ServerPrefStore>,
    pub ready: OnceLock<Ready>,
    // One poller per owner, but revoke and disable can also mutate its envelope.
    pub writes: Mutex<()>,
}

impl Contexts {
    pub fn notify(&self, owner: &str) {
        if let Some(ready) = self.ready.get() {
            ready(owner.to_owned());
        }
    }

    pub async fn load(&self, owner: &str) -> Result<Envelope, ChannelError> {
        if let Some(store) = &self.store
            && let Some(pref) = store.get(owner, WEIXIN_CONTEXT_KEY).await?
        {
            return serde_json::from_str(&pref.value)
                .map_err(|_| ChannelError::DecryptionFailed("invalid WeChat context".into()));
        }
        Ok(Envelope::default())
    }

    async fn save(&self, owner: &str, envelope: &Envelope) -> Result<(), ChannelError> {
        if let Some(store) = &self.store {
            store
                .put(owner, WEIXIN_CONTEXT_KEY, &serde_json::to_string(envelope)?)
                .await?;
        }
        Ok(())
    }

    pub async fn clear(&self, owner: &str) -> Result<(), ChannelError> {
        let _guard = self.writes.lock().await;
        if let Some(store) = &self.store {
            store.delete(owner, WEIXIN_CONTEXT_KEY).await?;
        }
        Ok(())
    }

    pub async fn forget(&self, owner: &str, wx: &str) -> Result<(), ChannelError> {
        let _guard = self.writes.lock().await;
        let mut envelope = self.load(owner).await?;
        if envelope.users.remove(wx).is_some() {
            self.save(owner, &envelope).await?;
        }
        Ok(())
    }

    #[cfg(feature = "weixin")]
    pub async fn restore(&self, owner: &str, bot: &str) -> Result<Envelope, ChannelError> {
        let _guard = self.writes.lock().await;
        let mut envelope = self.load(owner).await?;
        if envelope.bot_account_id != bot {
            envelope.bot_account_id = bot.to_owned();
            envelope.users.clear();
            self.save(owner, &envelope).await?;
        }
        Ok(envelope)
    }
}

#[cfg(feature = "weixin")]
pub(crate) struct ChatContextPort {
    pub owner: String,
    pub bot: String,
    pub repo: Arc<dyn IChannelRepository>,
    pub contexts: Arc<Contexts>,
}

#[cfg(feature = "weixin")]
impl ChatContextPort {
    pub async fn record(&self, wx: &str, token: &str) -> Result<(), ChannelError> {
        let guard = self.contexts.writes.lock().await;
        if self
            .repo
            .get_user_by_platform(&self.owner, wx, "weixin")
            .await?
            .is_none()
        {
            return Ok(());
        }
        let mut envelope = self.contexts.load(&self.owner).await?;
        if envelope.bot_account_id != self.bot {
            return Ok(());
        }
        envelope.seq = envelope
            .seq
            .checked_add(1)
            .ok_or_else(|| ChannelError::InvalidConfig("WeChat sequence exhausted".into()))?;
        envelope.users.insert(
            wx.into(),
            Credential {
                token: token.into(),
                at_ms: now_ms(),
                seq: envelope.seq,
            },
        );
        self.contexts.save(&self.owner, &envelope).await?;
        drop(guard);
        self.contexts.notify(&self.owner);
        Ok(())
    }
}
