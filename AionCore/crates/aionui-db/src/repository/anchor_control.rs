use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::acp_session::SaveRuntimeStateParams;
use crate::DbError;

/// Absent on databases written before context reset was introduced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpAnchorControl {
    pub anchor_epoch: u64,
    pub active_reset_request_id: Option<String>,
    pub active_attach_attempt: u64,
    pub idempotency_key: Option<String>,
    pub idempotency_scope: Option<String>,
}

impl AcpAnchorControl {
    pub fn decode(raw: &str) -> Result<Self, DbError> {
        let config: Value = serde_json::from_str(raw)
            .map_err(|error| DbError::Init(format!("invalid session_config JSON: {error}")))?;
        let config = config
            .as_object()
            .ok_or_else(|| DbError::Init("session_config is not a JSON object".into()))?;
        match config.get("anchor_control") {
            None | Some(Value::Null) => Ok(Self::default()),
            Some(control) => serde_json::from_value(control.clone())
                .map_err(|error| DbError::Init(format!("invalid anchor_control: {error}"))),
        }
    }

    pub fn ticket(&self, expected_prev_session_id: Option<String>) -> AcpAnchorTicket {
        AcpAnchorTicket {
            request_id: self.active_reset_request_id.clone(),
            anchor_epoch: self.anchor_epoch,
            attach_attempt: self.active_attach_attempt,
            expected_prev_session_id,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpAnchorTicket {
    pub request_id: Option<String>,
    pub anchor_epoch: u64,
    pub attach_attempt: u64,
    pub expected_prev_session_id: Option<String>,
}

impl AcpAnchorTicket {
    pub fn same_attempt(&self, other: &Self) -> bool {
        self.anchor_epoch == other.anchor_epoch
            && self.attach_attempt == other.attach_attempt
            && self.request_id == other.request_id
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcpResetConfigSeed {
    pub current_mode_id: Option<String>,
    pub current_model_id: Option<String>,
    pub assistant_snapshot_model_id: Option<String>,
    pub config_selections: HashMap<String, String>,
}

pub enum AcpAnchorWrite<'a> {
    Bind(&'a str),
    ClearDeadAnchor,
    SaveRuntime(SaveRuntimeStateParams<'a>),
    ClearForReset {
        control: &'a AcpAnchorControl,
        seed: &'a AcpResetConfigSeed,
    },
    ClearForContextReset {
        idle: Option<&'a crate::LeaderIdleCommit>,
        control: &'a AcpAnchorControl,
        seed: &'a AcpResetConfigSeed,
        receipt: &'a Value,
    },
    SaveContextResetReceipt(&'a Value),
    AdvanceAttempt(&'a AcpAnchorControl),
}

/// Serialize final commits and their local publication. Backend initialization
/// runs outside this lock so a stalled attempt can be superseded.
pub async fn lock_acp_session_anchor(conversation_id: &str) -> OwnedMutexGuard<()> {
    type Lock = AsyncMutex<()>;
    static LOCKS: LazyLock<Mutex<HashMap<String, Weak<Lock>>>> = LazyLock::new(Mutex::default);
    let lock = {
        let mut locks = LOCKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(conversation_id).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(Lock::new(()));
            locks.insert(conversation_id.to_owned(), Arc::downgrade(&lock));
            lock
        }
    };
    lock.lock_owned().await
}

type AttemptKey = (String, String, u64, u64);
static ACTIVE_ATTEMPTS: LazyLock<Mutex<HashMap<AttemptKey, Weak<AtomicBool>>>> = LazyLock::new(Mutex::default);

type HandoffKey = (String, String);
static HANDOFF_PINS: LazyLock<Mutex<HashMap<HandoffKey, Weak<()>>>> = LazyLock::new(Mutex::default);

/// The team coordinator owns this pin for the lifetime of its unpublished or
/// pending handoff. A stopped session drops it, including on process restart.
#[derive(Clone, Debug)]
pub struct AcpHandoffAnchorPin {
    _pin: Arc<()>,
}

pub fn pin_acp_handoff_anchor(conversation_id: &str, request_id: &str) -> AcpHandoffAnchorPin {
    let mut pins = HANDOFF_PINS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    pins.retain(|_, pin| pin.strong_count() > 0);
    let key = (conversation_id.to_owned(), request_id.to_owned());
    let pin = pins.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
        let pin = Arc::new(());
        pins.insert(key, Arc::downgrade(&pin));
        pin
    });
    AcpHandoffAnchorPin { _pin: pin }
}

pub(super) fn acp_handoff_anchor_is_pinned(conversation_id: &str, ticket: &AcpAnchorTicket) -> bool {
    let Some(request_id) = ticket.request_id.as_ref() else {
        return false;
    };
    HANDOFF_PINS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&(conversation_id.to_owned(), request_id.clone()))
        .is_some_and(|pin| pin.strong_count() > 0)
}

fn attempt_key(conversation_id: &str, ticket: &AcpAnchorTicket) -> Option<AttemptKey> {
    Some((
        conversation_id.to_owned(),
        ticket.request_id.clone()?,
        ticket.anchor_epoch,
        ticket.attach_attempt,
    ))
}

/// A task captures this flag before it starts work for a reset attempt.
pub fn acp_attach_attempt_flag(conversation_id: &str, ticket: &AcpAnchorTicket) -> Option<Arc<AtomicBool>> {
    let key = attempt_key(conversation_id, ticket)?;
    let mut active = ACTIVE_ATTEMPTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    active.retain(|_, flag| flag.strong_count() > 0);
    if let Some(flag) = active.get(&key).and_then(Weak::upgrade) {
        return Some(flag);
    }
    let flag = Arc::new(AtomicBool::new(false));
    active.insert(key, Arc::downgrade(&flag));
    Some(flag)
}

/// Called under the conversation's commit lock after the database advances
/// the attempt. The durable ticket still fences delayed SQL submissions.
pub fn invalidate_acp_attach_attempt(conversation_id: &str, ticket: &AcpAnchorTicket) {
    if let Some(key) = attempt_key(conversation_id, ticket)
        && let Some(flag) = ACTIVE_ATTEMPTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .and_then(Weak::upgrade)
    {
        flag.store(true, Ordering::SeqCst);
    }
}
