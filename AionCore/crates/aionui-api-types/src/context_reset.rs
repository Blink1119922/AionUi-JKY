use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextResetRequest {
    pub handoff_path: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextHandoffRetryRequest {
    pub handoff_path: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextHandoffSkipRequest {
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextBindingState {
    AnchorClearedAwaitingFirstTurn,
    BackendBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextHandoffState {
    None,
    Dispatched,
    VersionRead,
    PendingProbeConfirmation,
    FailedAwaitingRetry,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextResetReceipt {
    pub request_id: String,
    pub binding_state: ContextBindingState,
    pub new_backend_session_id: Option<String>,
    pub handoff_state: ContextHandoffState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_path: Option<String>,
    pub preserved_unread_count: u64,
    pub boot_generation: String,
    pub state_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

pub type ContextResetStatus = ContextResetReceipt;

macro_rules! diagnostic_codes {
    ($($variant:ident => $code:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum ContextResetDiagnostic {
            $(#[serde(rename = $code)] $variant),+
        }

        impl ContextResetDiagnostic {
            pub fn parse(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $code),+
                }
            }
        }
    };
}

diagnostic_codes! {
    UnsupportedAgentType => "unsupported_agent_type",
    MissingAcpSessionRow => "missing_acp_session_row",
    AnchorCasConflict => "anchor_cas_conflict",
    LegacyFallbackUnsupportedConfig => "legacy_fallback_unsupported_config",
    HandoffPathOutsideAllowedRoots => "handoff_path_outside_allowed_roots",
    HandoffPathReparsePoint => "handoff_path_reparse_point",
    HandoffPathUnavailable => "handoff_path_unavailable",
    HandoffNotRegularFile => "handoff_not_regular_file",
    HandoffMultipleLinks => "handoff_multiple_links",
    HandoffInvalidUtf8 => "handoff_invalid_utf8",
    HandoffSensitivePath => "handoff_sensitive_path",
    HandoffFileOwnedByAnotherConversation => "handoff_file_owned_by_another_conversation",
    HandoffTooLarge => "handoff_too_large",
    GuardFailedRulesUnavailable => "guard_failed_rules_unavailable",
    GuardFailedRulesChanged => "guard_failed_rules_changed",
}

impl std::fmt::Display for ContextResetDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::error::Error for ContextResetDiagnostic {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn context_reset_requests_accept_empty_bodies_and_reject_unknown_fields() {
        assert_eq!(
            from_value::<ContextResetRequest>(json!({})).unwrap(),
            ContextResetRequest::default()
        );
        assert_eq!(
            from_value::<ContextHandoffRetryRequest>(json!({})).unwrap(),
            ContextHandoffRetryRequest::default()
        );
        assert_eq!(
            from_value::<ContextHandoffSkipRequest>(json!({})).unwrap(),
            ContextHandoffSkipRequest::default()
        );
        assert!(from_value::<ContextResetRequest>(json!({"unknown": 1})).is_err());
        assert!(from_value::<ContextHandoffRetryRequest>(json!({"unknown": 1})).is_err());
        assert!(from_value::<ContextHandoffSkipRequest>(json!({"handoff_path": "handoff.md"})).is_err());
    }

    #[test]
    fn context_reset_receipt_and_diagnostic_use_stable_wire_values() {
        let receipt = ContextResetReceipt {
            request_id: "reset".into(),
            binding_state: ContextBindingState::AnchorClearedAwaitingFirstTurn,
            new_backend_session_id: None,
            handoff_state: ContextHandoffState::PendingProbeConfirmation,
            handoff_path: None,
            preserved_unread_count: 2,
            boot_generation: "boot".into(),
            state_version: 1,
            failure_reason: None,
        };
        assert_eq!(
            to_value(receipt).unwrap(),
            json!({
                "request_id": "reset", "binding_state": "anchor_cleared_awaiting_first_turn",
                "new_backend_session_id": null, "handoff_state": "pending_probe_confirmation",
                "preserved_unread_count": 2, "boot_generation": "boot", "state_version": 1
            })
        );
        assert_eq!(
            to_value(ContextResetDiagnostic::MissingAcpSessionRow).unwrap(),
            json!("missing_acp_session_row")
        );
    }
}
