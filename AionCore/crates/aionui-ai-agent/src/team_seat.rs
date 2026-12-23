//! In-memory authority shared by Team MCP, runtime helpers and agent factories.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use aionui_api_types::TeamMcpStdioConfig;
use tokio_util::sync::CancellationToken;

use crate::runtime_token::{generate_token, token_hash};

type CommitLock = Arc<tokio::sync::Mutex<()>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamSeatIdentity {
    pub user_id: String,
    pub team_id: String,
    pub session_generation: String,
    pub slot_id: String,
    pub conversation_id: String,
    pub credential_version: u64,
}

#[derive(Default)]
pub struct TeamSeatRegistry {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    version: u64,
    seats: HashMap<String, Seat>,
}

struct Seat {
    identity: TeamSeatIdentity,
    bearer: String,
    bearer_hash: String,
    revoked: CancellationToken,
    commit: CommitLock,
    mcp: bool,
    claim: Option<Claim>,
}

struct Claim {
    hash: String,
    expires: Instant,
}

impl TeamSeatRegistry {
    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn current(&self, user_id: &str, conversation_id: &str) -> Option<TeamSeatIdentity> {
        let state = self.state();
        state
            .seats
            .get(conversation_id)
            .filter(|seat| seat.identity.user_id == user_id)
            .map(|seat| seat.identity.clone())
    }

    pub fn is_current(&self, identity: &TeamSeatIdentity) -> bool {
        self.current(&identity.user_id, &identity.conversation_id).as_ref() == Some(identity)
    }

    /// Only the live session's own construction path may call this.
    pub fn runtime_mcp_config(
        &self,
        identity: &TeamSeatIdentity,
        config: &TeamMcpStdioConfig,
        private_claim: bool,
    ) -> Option<TeamMcpStdioConfig> {
        if config.team_id != identity.team_id || config.slot_id != identity.slot_id {
            return None;
        }
        let mut state = self.state();
        let seat = state.seats.get_mut(&identity.conversation_id)?;
        if seat.identity != *identity || !seat.mcp {
            return None;
        }
        let token = if private_claim {
            let ticket = generate_token();
            seat.claim = Some(Claim {
                hash: token_hash(&ticket),
                expires: Instant::now() + Duration::from_secs(120),
            });
            ticket
        } else {
            seat.bearer.clone()
        };
        Some(TeamMcpStdioConfig {
            token,
            ..config.clone()
        })
    }
}

/// One active team generation. Stopping it prevents all later issuance, even
/// from previously scheduled attachment work.
pub struct TeamSeatGeneration {
    registry: Arc<TeamSeatRegistry>,
    team_id: String,
    user_id: String,
    session_generation: String,
    stopped: CancellationToken,
    pending_fences: Mutex<Vec<(String, CommitLock)>>,
}

impl TeamSeatGeneration {
    pub fn new(registry: Arc<TeamSeatRegistry>, team_id: String, user_id: String, session_generation: String) -> Self {
        Self {
            registry,
            team_id,
            user_id,
            session_generation,
            stopped: CancellationToken::new(),
            pending_fences: Mutex::new(Vec::new()),
        }
    }

    fn fences(&self) -> MutexGuard<'_, Vec<(String, CommitLock)>> {
        self.pending_fences.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn owns(&self, seat: &Seat) -> bool {
        seat.identity.team_id == self.team_id
            && seat.identity.session_generation == self.session_generation
            && seat.identity.user_id == self.user_id
    }

    pub fn rotate(&self, slot_id: &str, conversation_id: &str, mcp: bool) -> Option<TeamSeatIdentity> {
        let mut state = self.registry.state();
        if self.stopped.is_cancelled() {
            return None;
        }
        state.version = state.version.checked_add(1).expect("seat credential version exhausted");
        let identity = TeamSeatIdentity {
            user_id: self.user_id.clone(),
            team_id: self.team_id.clone(),
            session_generation: self.session_generation.clone(),
            slot_id: slot_id.to_owned(),
            conversation_id: conversation_id.to_owned(),
            credential_version: state.version,
        };
        let bearer = generate_token();
        if let Some(old) = state.seats.insert(
            conversation_id.to_owned(),
            Seat {
                identity: identity.clone(),
                bearer_hash: token_hash(&bearer),
                bearer,
                revoked: self.stopped.child_token(),
                commit: Arc::new(tokio::sync::Mutex::new(())),
                mcp,
                claim: None,
            },
        ) {
            old.revoked.cancel();
            self.fences().push((old.identity.slot_id, old.commit));
        }
        Some(identity)
    }

    pub fn revoke(&self, slot_id: &str) {
        self.revoke_seats(Some(slot_id));
    }

    pub fn stop(&self) {
        self.revoke_seats(None);
    }

    fn revoke_seats(&self, slot_id: Option<&str>) {
        let mut state = self.registry.state();
        let mut fences = self.fences();
        if slot_id.is_none() {
            self.stopped.cancel();
        }
        state.seats.retain(|_, seat| {
            if self.owns(seat) && slot_id.is_none_or(|slot| seat.identity.slot_id == slot) {
                seat.revoked.cancel();
                fences.push((seat.identity.slot_id.clone(), seat.commit.clone()));
                false
            } else {
                true
            }
        });
    }

    /// Wait for commits under displaced credentials of this slot.
    pub async fn fence_slot(&self, slot_id: &str) {
        self.wait_for_commits(Some(slot_id)).await;
    }

    /// Wait for commits under every displaced credential in this generation.
    pub async fn fence_all(&self) {
        self.wait_for_commits(None).await;
    }

    async fn wait_for_commits(&self, slot_id: Option<&str>) {
        // Keep displaced locks visible until their writes have drained. A concurrent
        // stop or a replacement for a cancelled waiter must be able to wait too.
        let targets: Vec<_> = self
            .fences()
            .iter()
            .filter(|(slot, _)| slot_id.is_none_or(|id| slot == id))
            .map(|(_, commit)| commit.clone())
            .collect();
        for commit in targets {
            let _guard = commit.lock().await;
            self.fences().retain(|(_, lock)| !Arc::ptr_eq(lock, &commit));
        }
    }

    pub async fn rotate_and_fence(&self, slot_id: &str, conversation_id: &str, mcp: bool) -> Option<TeamSeatIdentity> {
        let next = self.rotate(slot_id, conversation_id, mcp);
        self.fence_slot(slot_id).await;
        next
    }

    pub async fn revoke_and_fence(&self, slot_id: &str) {
        self.revoke(slot_id);
        self.fence_slot(slot_id).await;
    }

    pub async fn stop_and_fence(&self) {
        self.stop();
        self.fence_all().await;
    }

    pub fn mcp_enabled(&self, slot_id: &str, conversation_id: &str) -> Option<bool> {
        let state = self.registry.state();
        state
            .seats
            .get(conversation_id)
            .filter(|seat| self.owns(seat) && seat.identity.slot_id == slot_id)
            .map(|seat| seat.mcp)
    }

    pub fn shutdown_signal(&self) -> CancellationToken {
        self.stopped.clone()
    }

    pub fn cancellation_token(&self, identity: &TeamSeatIdentity) -> CancellationToken {
        let state = self.registry.state();
        state
            .seats
            .get(&identity.conversation_id)
            .filter(|seat| self.owns(seat) && seat.identity == *identity)
            .map(|seat| seat.revoked.clone())
            .unwrap_or_else(|| {
                let cancelled = CancellationToken::new();
                cancelled.cancel();
                cancelled
            })
    }

    pub fn authenticate(&self, token: &str) -> Option<(TeamSeatIdentity, CancellationToken)> {
        let hash = token_hash(token);
        let state = self.registry.state();
        state
            .seats
            .values()
            .find(|seat| self.owns(seat) && seat.mcp && seat.bearer_hash == hash)
            .map(|seat| (seat.identity.clone(), seat.revoked.clone()))
    }

    /// Acquire the per-seat durable commit guard for `identity`, cancelling
    /// immediately if `identity` is revoked while waiting and re-checking
    /// currency after acquiring the lock.
    pub async fn begin_commit(&self, identity: &TeamSeatIdentity) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let (commit, revoked) = {
            let state = self.registry.state();
            let seat = state.seats.get(&identity.conversation_id)?;
            if !self.owns(seat) || seat.identity != *identity {
                return None;
            }
            (seat.commit.clone(), seat.revoked.clone())
        };
        let guard = tokio::select! {
            biased;
            _ = revoked.cancelled() => return None,
            guard = commit.lock_owned() => guard,
        };
        if !self.is_current(identity) {
            drop(guard);
            return None;
        }
        Some(guard)
    }

    pub fn is_current(&self, identity: &TeamSeatIdentity) -> bool {
        identity.team_id == self.team_id
            && identity.session_generation == self.session_generation
            && identity.user_id == self.user_id
            && self.registry.is_current(identity)
    }

    pub fn runtime_mcp_config(
        &self,
        identity: &TeamSeatIdentity,
        config: &TeamMcpStdioConfig,
        private_claim: bool,
    ) -> Option<TeamMcpStdioConfig> {
        if !self.is_current(identity) {
            return None;
        }
        self.registry.runtime_mcp_config(identity, config, private_claim)
    }

    pub fn claim(&self, slot_id: &str, ticket: &str) -> Option<String> {
        let hash = token_hash(ticket);
        let mut state = self.registry.state();
        let seat = state.seats.values_mut().find(|seat| {
            self.owns(seat)
                && seat.mcp
                && seat.identity.slot_id == slot_id
                && seat.claim.as_ref().is_some_and(|claim| claim.hash == hash)
        })?;
        (seat.claim.take()?.expires > Instant::now()).then(|| seat.bearer.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_is_single_use_and_rotation_revokes_only_its_seat() {
        let registry = Arc::new(TeamSeatRegistry::default());
        let generation = TeamSeatGeneration::new(registry.clone(), "team".into(), "user".into(), "gen".into());
        let lead = generation.rotate("lead", "conv-lead", true).unwrap();
        let other = generation.rotate("other", "conv-other", true).unwrap();
        let config = TeamMcpStdioConfig {
            team_id: "team".into(),
            port: 12345,
            token: String::new(),
            slot_id: "lead".into(),
            binary_path: "aioncore".into(),
        };
        let ticket = registry.runtime_mcp_config(&lead, &config, true).unwrap();
        assert!(generation.claim("other", &ticket.token).is_none());
        let bearer = generation.claim("lead", &ticket.token).unwrap();
        assert!(generation.claim("lead", &ticket.token).is_none());
        let (verified, revoked) = generation.authenticate(&bearer).unwrap();
        assert_eq!(verified, lead);
        let replacement = generation.rotate("lead", "conv-lead", false).unwrap();
        assert!(revoked.is_cancelled());
        assert!(replacement.credential_version > lead.credential_version);
        assert!(generation.authenticate(&bearer).is_none());
        assert!(registry.runtime_mcp_config(&replacement, &config, true).is_none());
        assert!(registry.is_current(&other));
        generation.stop();
        assert!(generation.rotate("other", "conv-other", true).is_none());
        assert!(!registry.is_current(&other));
    }
}
