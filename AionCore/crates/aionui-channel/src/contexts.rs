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
    #[serde(default)]
    pushes: HashMap<String, Vec<PushRecord>>,
}

#[derive(Serialize, Deserialize)]
pub struct PushRecord {
    pub(crate) conversation_id: String,
    pub(crate) message_id: String,
    pub(crate) parts: Vec<PushPart>,
    pub(crate) complete_shown_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PushPart {
    pub ids: Vec<String>,
    pub head: String,
}

#[cfg(feature = "weixin")]
impl Envelope {
    fn append(
        &mut self,
        wx: &str,
        article: &aionui_conversation::stream_relay::FinalArticleRef,
        part: PushPart,
        complete: Option<i64>,
    ) {
        let records = self.pushes.entry(wx.into()).or_default();
        // Keep consecutive runs together. Interleaved articles must still evict in wire order.
        if let Some(last) = records.last_mut()
            && last.conversation_id == article.conversation_id
            && last.message_id == article.message_id
            && last.complete_shown_at.is_none()
        {
            last.parts.push(part);
            last.complete_shown_at = complete;
        } else {
            records.push(PushRecord {
                conversation_id: article.conversation_id.clone(),
                message_id: article.message_id.clone(),
                parts: vec![part],
                complete_shown_at: complete,
            });
        }
        let mut excess = records.iter().map(|r| r.parts.len()).sum::<usize>().saturating_sub(200);
        while excess > 0 {
            let count = excess.min(records[0].parts.len());
            records[0].parts.drain(..count);
            if records[0].parts.is_empty() {
                records.remove(0);
            }
            excess -= count;
        }
    }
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

    pub async fn pushes(&self, owner: &str, wx: &str) -> Result<Vec<PushRecord>, ChannelError> {
        Ok(self.load(owner).await?.pushes.remove(wx).unwrap_or_default())
    }

    pub async fn settle(&self, owner: &str) -> Result<(), ChannelError> {
        let _guard = self.writes.lock().await;
        let mut envelope = self.load(owner).await?;
        let mut changed = false;
        for record in envelope.pushes.values_mut().flatten() {
            changed |= record.complete_shown_at.take().is_some();
        }
        if changed {
            self.save(owner, &envelope).await?;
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
        let removed = envelope.users.remove(wx).is_some();
        if envelope.pushes.remove(wx).is_some() || removed {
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
            envelope.pushes.clear();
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
    pub async fn log_push(
        &self,
        wx: &str,
        row_id: &str,
        article: &aionui_conversation::stream_relay::FinalArticleRef,
        part: PushPart,
        complete: Option<i64>,
    ) -> Result<(), ChannelError> {
        let _guard = self.contexts.writes.lock().await;
        if self
            .repo
            .get_user_by_platform(&self.owner, wx, "weixin")
            .await?
            .is_none_or(|row| row.id != row_id)
        {
            return Ok(());
        }
        let mut envelope = self.contexts.load(&self.owner).await?;
        if envelope.bot_account_id == self.bot && envelope.users.contains_key(wx) {
            envelope.append(wx, article, part, complete);
            self.contexts.save(&self.owner, &envelope).await?;
        }
        Ok(())
    }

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

#[cfg(all(test, feature = "weixin"))]
mod tests {
    use super::*;

    #[test]
    fn legacy_envelope_and_per_user_fifo_across_interleaved_articles() {
        let mut envelope: Envelope = serde_json::from_str(r#"{"bot_account_id":"bot","seq":9,"users":{}}"#).unwrap();
        assert!(envelope.pushes.is_empty());
        let mut article = aionui_conversation::stream_relay::FinalArticleRef {
            conversation_id: "a".into(),
            message_id: "m".into(),
            content_sha256: String::new(),
        };
        let part = |n: usize| PushPart {
            ids: vec![n.to_string()],
            head: "line".into(),
        };
        envelope.append("other", &article, part(0), Some(1));
        for i in 0..203 {
            article.conversation_id = if i == 2 { "b" } else { "a" }.into();
            envelope.append("wx", &article, part(i), (i == 202).then_some(999));
        }
        assert_eq!(envelope.pushes["other"][0].parts[0].ids, ["0"]);
        let records = &envelope.pushes["wx"];
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].parts.len(), 200);
        assert_eq!(records[0].parts[0].ids, ["3"]);
        assert_eq!(records[0].complete_shown_at, Some(999));
        assert_eq!(envelope.seq, 9);
    }
}
