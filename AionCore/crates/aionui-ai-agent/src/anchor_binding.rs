use aionui_api_types::ContextBindingState;
use aionui_db::{AcpAnchorTicket, AcpAnchorWrite, IAcpSessionRepository};
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSessionInfo {
    pub backend_session_id: String,
    pub anchor_epoch: u64,
    pub attach_attempt: u64,
    pub request_id: Option<String>,
    pub persisted: bool,
}

impl BoundSessionInfo {
    pub fn matches_attempt(&self, ticket: &AcpAnchorTicket) -> bool {
        self.anchor_epoch == ticket.anchor_epoch
            && self.attach_attempt == ticket.attach_attempt
            && self.request_id == ticket.request_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextBindingProgress {
    BackendBound(BoundSessionInfo),
    AnchorClearedAwaitingFirstTurn,
}

impl ContextBindingProgress {
    pub fn state(&self) -> ContextBindingState {
        match self {
            Self::BackendBound(_) => ContextBindingState::BackendBound,
            Self::AnchorClearedAwaitingFirstTurn => ContextBindingState::AnchorClearedAwaitingFirstTurn,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AnchorBindingError {
    #[error("anchor_cas_conflict")]
    AnchorCasConflict,
    #[error("The backend binding could not be saved")]
    Persistence,
    #[error("The backend binding channel closed")]
    Closed,
    #[error("The backend did not bind in time")]
    Timeout,
}

pub type AnchorBindingResult = Result<BoundSessionInfo, AnchorBindingError>;

#[derive(Clone)]
pub(crate) struct BindingPublication {
    bound: watch::Sender<Option<BoundSessionInfo>>,
    result: watch::Sender<Option<AnchorBindingResult>>,
}

impl Default for BindingPublication {
    fn default() -> Self {
        Self {
            bound: watch::channel(None).0,
            result: watch::channel(None).0,
        }
    }
}

impl BindingPublication {
    pub(crate) fn bound_watch(&self) -> watch::Receiver<Option<BoundSessionInfo>> {
        self.bound.subscribe()
    }

    pub(crate) fn result_watch(&self) -> watch::Receiver<Option<AnchorBindingResult>> {
        self.result.subscribe()
    }

    pub(crate) fn session_id(&self) -> Option<String> {
        self.bound.borrow().as_ref().map(|info| info.backend_session_id.clone())
    }

    pub(crate) fn publish(&self, sid: &str, ticket: &AcpAnchorTicket, persisted: bool) {
        let info = BoundSessionInfo {
            backend_session_id: sid.to_owned(),
            anchor_epoch: ticket.anchor_epoch,
            attach_attempt: ticket.attach_attempt,
            request_id: ticket.request_id.clone(),
            persisted,
        };
        self.bound.send_replace(Some(info.clone()));
        self.result.send_replace(Some(Ok(info)));
    }

    pub(crate) fn reject(&self, error: AnchorBindingError) {
        self.bound.send_replace(None);
        self.result.send_replace(Some(Err(error)));
    }

    pub(crate) fn clear(&self) {
        self.bound.send_replace(None);
        self.result.send_replace(None);
    }
}

/// Use inside the conversation's commit boundary. All zero-row results are
/// explicit conflicts and never advance the caller's expected session ID.
pub(crate) async fn commit_anchor_write(
    repo: &dyn IAcpSessionRepository,
    user_id: &str,
    conversation_id: &str,
    ticket: &AcpAnchorTicket,
    write: AcpAnchorWrite<'_>,
) -> Result<(), AnchorBindingError> {
    match repo
        .compare_and_swap_anchor_for_user(user_id, conversation_id, ticket, write)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::warn!(
                conversation_id,
                anchor_epoch = ticket.anchor_epoch,
                attach_attempt = ticket.attach_attempt,
                code = "anchor_cas_conflict",
                "ACP session write rejected by the anchor commit barrier"
            );
            Err(AnchorBindingError::AnchorCasConflict)
        }
        Err(error) => {
            tracing::warn!(conversation_id, error = %error, "ACP session write failed");
            Err(AnchorBindingError::Persistence)
        }
    }
}
