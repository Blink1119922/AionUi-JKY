use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use crate::team_seat::{TeamSeatIdentity, TeamSeatRegistry};

use dashmap::DashMap;
use getrandom::getrandom;
use sha2::{Digest, Sha256};

pub const TEAM_RUNTIME_TOKEN_SESSION_GENERATION: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeTokenScope {
    TeamContext,
    TeamCall,
    /// Conversation-scoped helper CLI access (`aioncore config` / `diagnose`
    /// invoked from inside an agent conversation). Grants the token holder the
    /// bound user's identity on ordinary API routes via the auth middleware's
    /// runtime-token channel — it does NOT grant team-tools access.
    ConversationHelper,
}

impl RuntimeTokenScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TeamContext => "team:context",
            Self::TeamCall => "team:call",
            Self::ConversationHelper => "conversation:helper",
        }
    }
}

#[derive(Clone)]
pub struct RuntimeTokenIssue {
    pub token: String,
    pub claims: RuntimeTokenClaims,
}

impl std::fmt::Debug for RuntimeTokenIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTokenIssue")
            .field("token", &"<redacted>")
            .field("claims", &self.claims)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTokenClaims {
    pub user_id: String,
    pub conversation_id: String,
    pub scopes: HashSet<RuntimeTokenScope>,
    pub issued_at: SystemTime,
    pub session_generation: String,
    pub team_seat: Option<TeamSeatIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeTokenError {
    Missing,
    Unknown,
    UserMismatch,
    ConversationMismatch,
    ScopeMissing,
    GenerationMismatch,
}

#[derive(Default)]
pub struct RuntimeTokenService {
    tokens: DashMap<String, RuntimeTokenEntry>,
    team_seats: Arc<TeamSeatRegistry>,
    issuance: std::sync::Mutex<()>,
}

#[derive(Clone)]
struct RuntimeTokenEntry {
    token: String,
    claims: RuntimeTokenClaims,
}

impl RuntimeTokenService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issue(
        &self,
        user_id: impl Into<String>,
        conversation_id: impl Into<String>,
        session_generation: impl Into<String>,
        scopes: impl IntoIterator<Item = RuntimeTokenScope>,
    ) -> RuntimeTokenIssue {
        let _issue = self.issuance.lock().unwrap_or_else(|error| error.into_inner());
        self.issue_bound(
            user_id.into(),
            conversation_id.into(),
            session_generation.into(),
            scopes,
            None,
        )
    }

    pub fn team_seats(&self) -> Arc<TeamSeatRegistry> {
        self.team_seats.clone()
    }

    pub fn issue_for_runtime(
        &self,
        user_id: &str,
        conversation_id: &str,
        team_id: Option<&str>,
    ) -> Option<RuntimeTokenIssue> {
        let _issue = self.issuance.lock().unwrap_or_else(|error| error.into_inner());
        let mut scopes = vec![RuntimeTokenScope::ConversationHelper];
        let seat = if let Some(team_id) = team_id {
            let seat = self.team_seats.current(user_id, conversation_id)?;
            if seat.team_id != team_id {
                return None;
            }
            scopes.extend([RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall]);
            Some(seat)
        } else {
            None
        };
        let generation = seat
            .as_ref()
            .map_or(TEAM_RUNTIME_TOKEN_SESSION_GENERATION, |seat| &seat.session_generation);
        Some(self.issue_bound(
            user_id.to_owned(),
            conversation_id.to_owned(),
            generation.to_owned(),
            scopes,
            seat,
        ))
    }

    fn issue_bound(
        &self,
        user_id: String,
        conversation_id: String,
        session_generation: String,
        scopes: impl IntoIterator<Item = RuntimeTokenScope>,
        team_seat: Option<TeamSeatIdentity>,
    ) -> RuntimeTokenIssue {
        let scopes = scopes.into_iter().collect::<HashSet<_>>();
        if let Some(existing) = self.existing_token(
            &user_id,
            &conversation_id,
            &session_generation,
            &scopes,
            team_seat.as_ref(),
        ) {
            return existing;
        }
        let token = generate_token();
        let claims = RuntimeTokenClaims {
            user_id,
            conversation_id,
            scopes,
            issued_at: SystemTime::now(),
            session_generation,
            team_seat,
        };
        self.invalidate_conversation(&claims.user_id, &claims.conversation_id);
        self.tokens.insert(
            token_hash(&token),
            RuntimeTokenEntry {
                token: token.clone(),
                claims: claims.clone(),
            },
        );
        RuntimeTokenIssue { token, claims }
    }

    fn existing_token(
        &self,
        user_id: &str,
        conversation_id: &str,
        session_generation: &str,
        scopes: &HashSet<RuntimeTokenScope>,
        team_seat: Option<&TeamSeatIdentity>,
    ) -> Option<RuntimeTokenIssue> {
        self.tokens.iter().find_map(|entry| {
            let token_entry = entry.value();
            let claims = &token_entry.claims;
            if claims.user_id == user_id
                && claims.conversation_id == conversation_id
                && claims.session_generation == session_generation
                && claims.team_seat.as_ref() == team_seat
                && scopes.is_subset(&claims.scopes)
            {
                Some(RuntimeTokenIssue {
                    token: token_entry.token.clone(),
                    claims: claims.clone(),
                })
            } else {
                None
            }
        })
    }

    pub fn validate(
        &self,
        raw_token: Option<&str>,
        user_id: &str,
        conversation_id: &str,
        scope: RuntimeTokenScope,
        session_generation: &str,
    ) -> Result<RuntimeTokenClaims, RuntimeTokenError> {
        let claims = self.validate_binding(raw_token, user_id, conversation_id, scope)?;
        if claims.session_generation != session_generation {
            return Err(RuntimeTokenError::GenerationMismatch);
        }
        Ok(claims)
    }

    pub fn validate_for_runtime(
        &self,
        raw_token: Option<&str>,
        user_id: &str,
        conversation_id: &str,
        scope: RuntimeTokenScope,
    ) -> Result<RuntimeTokenClaims, RuntimeTokenError> {
        let claims = self.validate_binding(raw_token, user_id, conversation_id, scope)?;
        if claims.team_seat.is_none()
            && (claims.session_generation != TEAM_RUNTIME_TOKEN_SESSION_GENERATION
                || self.team_seats.current(user_id, conversation_id).is_some())
        {
            return Err(RuntimeTokenError::GenerationMismatch);
        }
        Ok(claims)
    }

    fn validate_binding(
        &self,
        raw_token: Option<&str>,
        user_id: &str,
        conversation_id: &str,
        scope: RuntimeTokenScope,
    ) -> Result<RuntimeTokenClaims, RuntimeTokenError> {
        let raw_token = raw_token
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(RuntimeTokenError::Missing)?;
        let Some(entry) = self.tokens.get(&token_hash(raw_token)) else {
            return Err(RuntimeTokenError::Unknown);
        };
        let claims = entry.value().claims.clone();
        drop(entry);
        if claims.user_id != user_id {
            return Err(RuntimeTokenError::UserMismatch);
        }
        if claims.conversation_id != conversation_id {
            return Err(RuntimeTokenError::ConversationMismatch);
        }
        if !claims.scopes.contains(&scope) {
            return Err(RuntimeTokenError::ScopeMissing);
        }
        if claims
            .team_seat
            .as_ref()
            .is_some_and(|seat| !self.team_seats.is_current(seat))
        {
            return Err(RuntimeTokenError::GenerationMismatch);
        }
        Ok(claims)
    }

    pub fn invalidate_conversation(&self, user_id: &str, conversation_id: &str) {
        self.tokens
            .retain(|_, entry| !(entry.claims.user_id == user_id && entry.claims.conversation_id == conversation_id));
    }

    pub fn invalidate_conversation_id(&self, conversation_id: &str) {
        self.tokens
            .retain(|_, entry| entry.claims.conversation_id != conversation_id);
    }

    pub fn invalidate_generation(&self, conversation_id: &str, session_generation: &str) {
        self.tokens.retain(|_, claims| {
            !(claims.claims.conversation_id == conversation_id
                && claims.claims.session_generation == session_generation)
        });
    }
}

pub(crate) fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom(&mut bytes).expect("OS random source must be available");
    hex::encode(bytes)
}

pub(crate) fn token_hash(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_issued_token_for_matching_runtime_context() {
        let service = RuntimeTokenService::new();
        let issue = service.issue(
            "user-1",
            "conv-1",
            "gen-1",
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );

        let claims = service
            .validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                "gen-1",
            )
            .unwrap();
        assert_eq!(claims.user_id, "user-1");
        assert!(claims.scopes.contains(&RuntimeTokenScope::TeamCall));
    }

    #[test]
    fn rejects_missing_mismatched_scope_and_generation() {
        let service = RuntimeTokenService::new();
        let issue = service.issue("user-1", "conv-1", "gen-1", [RuntimeTokenScope::TeamContext]);
        assert_eq!(
            service.validate(None, "user-1", "conv-1", RuntimeTokenScope::TeamContext, "gen-1"),
            Err(RuntimeTokenError::Missing)
        );
        assert_eq!(
            service.validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                "gen-1"
            ),
            Err(RuntimeTokenError::ScopeMissing)
        );
        assert_eq!(
            service.validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamContext,
                "gen-2"
            ),
            Err(RuntimeTokenError::GenerationMismatch)
        );
    }

    #[test]
    fn invalidation_removes_matching_conversation_tokens() {
        let service = RuntimeTokenService::new();
        let issue = service.issue("user-1", "conv-1", "gen-1", [RuntimeTokenScope::TeamContext]);
        service.invalidate_conversation("user-1", "conv-1");
        assert_eq!(
            service.validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamContext,
                "gen-1"
            ),
            Err(RuntimeTokenError::Unknown)
        );
    }

    #[test]
    fn issuing_replacement_token_invalidates_previous_conversation_token() {
        let service = RuntimeTokenService::new();
        let first = service.issue(
            "user-1",
            "conv-1",
            "gen-1",
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );
        let second = service.issue(
            "user-1",
            "conv-1",
            "gen-2",
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );

        assert_eq!(
            service.validate(
                Some(&first.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                "gen-1"
            ),
            Err(RuntimeTokenError::Unknown)
        );
        service
            .validate(
                Some(&second.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                "gen-2",
            )
            .unwrap();
    }

    #[test]
    fn repeated_issue_for_same_runtime_generation_reuses_existing_token() {
        let service = RuntimeTokenService::new();
        let first = service.issue(
            "user-1",
            "conv-1",
            "gen-1",
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );
        let second = service.issue(
            "user-1",
            "conv-1",
            "gen-1",
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );

        assert_eq!(first.token, second.token);
        service
            .validate(
                Some(&first.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                "gen-1",
            )
            .unwrap();
    }

    #[test]
    fn token_lifetime_is_bound_to_explicit_invalidation_not_wall_clock_ttl() {
        let service = RuntimeTokenService::new();
        let issue = service.issue("user-1", "conv-1", "gen-1", [RuntimeTokenScope::TeamContext]);

        service
            .validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamContext,
                "gen-1",
            )
            .unwrap();
    }

    #[test]
    fn invalidate_conversation_id_revokes_tokens_for_conversation() {
        let service = RuntimeTokenService::new();
        let issue = service.issue("user-1", "conv-1", "gen-1", [RuntimeTokenScope::TeamContext]);

        service.invalidate_conversation_id("conv-1");

        assert_eq!(
            service.validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamContext,
                "gen-1"
            ),
            Err(RuntimeTokenError::Unknown)
        );
    }

    #[test]
    fn debug_redacts_raw_token() {
        let service = RuntimeTokenService::new();
        let issue = service.issue("user-1", "conv-1", "gen-1", [RuntimeTokenScope::TeamContext]);
        let debug = format!("{issue:?}");
        assert!(!debug.contains(&issue.token));
        assert!(debug.contains("<redacted>"));
    }
}
