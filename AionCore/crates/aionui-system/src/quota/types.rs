use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaProvider {
    Claude,
    Codex,
    Antigravity,
}

impl QuotaProvider {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    pub const fn service_name(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE CODE",
            Self::Codex => "CHATGPT",
            Self::Antigravity => "ANTIGRAVITY",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaAccountStatus {
    Ok,
    Unavailable,
    Stale,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub key: String,
    pub label: String,
    pub long_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_pending_refresh: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaExtraUsage {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utilization: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CreditsBalance {
    Text(String),
    Number(serde_json::Number),
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaExtras {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_cards_available: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_cards_applicable: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_balance: Option<CreditsBalance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_unlimited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<QuotaExtraUsage>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQuotaAccountSummary {
    pub account_key: String,
    pub provider: QuotaProvider,
    pub display_account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub is_active: bool,
    pub last_active_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fetched_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<QuotaWindow>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaAccount {
    pub provider: QuotaProvider,
    pub service_name: String,
    pub status: QuotaAccountStatus,
    pub windows: Vec<QuotaWindow>,
    pub fetched_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extras: Option<QuotaExtras>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_accounts: Option<Vec<SavedQuotaAccountSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_code: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct QuotaHistoryPoint {
    pub t: i64,
    pub v: BTreeMap<String, f64>,
}

pub type QuotaHistory = BTreeMap<QuotaProvider, Vec<QuotaHistoryPoint>>;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub accounts: Vec<QuotaAccount>,
    pub history: QuotaHistory,
    pub updated_at: i64,
}

#[derive(Debug, Default, Deserialize)]
pub struct RefreshQuotaRequest {
    pub provider: Option<QuotaProvider>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchQuotaAccountRequest {
    pub provider: QuotaProvider,
    pub account_key: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InFlightConversationInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_team: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ExternalProcessInfo {
    pub pid: u32,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchQuotaAccountPreconditionDetails {
    pub in_flight_conversations: Vec<InFlightConversationInfo>,
    pub external_processes: Vec<ExternalProcessInfo>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn refresh_and_switch_defaults_match_the_frontend() {
        let refresh: RefreshQuotaRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(refresh.provider, None);

        let switch: SwitchQuotaAccountRequest = serde_json::from_value(json!({
            "provider": "antigravity",
            "accountKey": "fixture"
        }))
        .unwrap();
        assert_eq!(switch.provider, QuotaProvider::Antigravity);
        assert_eq!(switch.account_key, "fixture");
        assert!(!switch.force);
    }

    #[test]
    fn switch_precondition_serializes_the_frontend_fields() {
        let details = SwitchQuotaAccountPreconditionDetails {
            in_flight_conversations: vec![InFlightConversationInfo {
                id: "conversation-fixture".into(),
                title: None,
                is_team: Some(true),
            }],
            external_processes: vec![ExternalProcessInfo {
                pid: 42,
                name: "Antigravity.exe".into(),
            }],
        };

        assert_eq!(
            serde_json::to_value(details).unwrap(),
            json!({
                "inFlightConversations": [{"id": "conversation-fixture", "isTeam": true}],
                "externalProcesses": [{"pid": 42, "name": "Antigravity.exe"}]
            })
        );
    }
}
