use aionui_api_types::{AntigravityAttemptFailure, InnerAttemptCount};
use serde_json::Value;

#[derive(Debug)]
pub(super) enum ModelVerification {
    Verified,
    Unverified,
}

pub(crate) fn log_turn_model(session_id: &str, turn_gen: u64, requested: Option<&str>, actual: Option<&str>) {
    let model_verification = if actual.is_some() {
        ModelVerification::Verified
    } else {
        ModelVerification::Unverified
    };
    tracing::info!(session_id, turn_gen, requested_model = ?requested, actual_model = ?actual,
        ?model_verification, "Antigravity turn model verification");
}

pub(crate) fn model_rejected(requested: &str, actual: Option<&str>) -> String {
    match actual {
        Some(actual) => format!(
            "Antigravity reported model '{actual}' instead of the selected model '{requested}'. Please select an available model."
        ),
        None => format!(
            "Antigravity rejected or ignored the selected model '{requested}'. Please select an available model."
        ),
    }
}

pub(crate) fn model_rejected_detail(requested: &str, detail: &str) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty() || trimmed == "set rejected" {
        model_rejected(requested, None)
    } else {
        format!(
            "Antigravity rejected or ignored the selected model '{requested}': {trimmed}. Please select an available model."
        )
    }
}

pub(crate) fn is_model_rejection(text: &str) -> bool {
    let text = text.to_ascii_lowercase().replace('_', " ");
    [
        "invalid model",
        "model not found",
        "unknown model",
        "model does not exist",
        "model rejected",
        "unsupported model",
    ]
    .iter()
    .any(|reason| text.contains(reason))
}

pub(crate) fn upstream_unavailable(status: Option<u16>, text: &str) -> bool {
    if status.is_some_and(|status| status != 503) {
        return false;
    }
    let text = text.to_ascii_lowercase().replace(['_', '-'], " ");
    let excluded = [
        "401",
        "403",
        "auth required",
        "authrequired",
        "not logged in",
        "sign in",
        "signed out",
        "authentication",
        "unauthenticated",
        "unauthorized",
        "forbidden",
        "access denied",
        "permission denied",
        "invalid model",
        "model not found",
        "unknown model",
        "model rejected",
        "unsupported model",
        "model does not exist",
        "billing",
        "balance",
        "credit",
        "context window",
        "context length",
        "context limit",
        "context too large",
        "invalid params",
        "invalid parameters",
        "invalid request",
        "cancelled",
        "canceled",
    ];
    if excluded.iter().any(|reason| text.contains(reason)) {
        return false;
    }
    let overload_signals = [
        "http 503",
        "status 503",
        "service unavailable",
        "overloaded",
        "overload error",
        "upstream overload",
        "server overload",
        "model overload",
        "upstream unavailable",
        "temporarily unavailable",
    ];
    status == Some(503) || text.trim() == "503" || overload_signals.iter().any(|signal| text.contains(signal))
}

fn count_rpc_attempts(data: Option<&Value>) -> InnerAttemptCount {
    let Some(data) = data else {
        return InnerAttemptCount::Known(1);
    };
    if ["cli_attempts_unknown", "attempts_unknown"]
        .iter()
        .any(|key| data[*key] == true)
    {
        return InnerAttemptCount::Unknown;
    }
    let mut count = 1;
    for (key, minimum, extra) in [("cli_attempts", 1, 0), ("attempts", 1, 0), ("retry_count", 0, 1)] {
        if let Some(value) = data.get(key) {
            let Some(value) = value.as_u64().filter(|value| *value >= minimum) else {
                return InnerAttemptCount::Unknown;
            };
            count = count.max(value.saturating_add(extra));
        }
    }
    InnerAttemptCount::Known(u8::try_from(count).unwrap_or(u8::MAX))
}

pub(crate) fn rpc_failure(error: &Value) -> AntigravityAttemptFailure {
    let data = error.get("data");
    let statuses = ["status", "http_status", "upstream_status", "httpStatusCode"];
    let mut status = error["code"]
        .as_u64()
        .filter(|code| (400..600).contains(code))
        .map(|code| code as u16);
    let mut text = error["message"].as_str().unwrap_or_default().to_owned();
    if let Some(data) = data {
        if let Some(detail) = data.as_str() {
            text.push(' ');
            text.push_str(detail);
        }
        for key in statuses
            .into_iter()
            .chain(["message", "error", "reason", "code", "error_code"])
        {
            let Some(value) = data.get(key) else { continue };
            if statuses.contains(&key) {
                let code = value
                    .as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| value.as_str()?.parse().ok());
                if code.is_some() && status.is_none_or(|current| current == 503) {
                    status = code;
                }
            }
            if let Some(value) = value.as_str() {
                text.push(' ');
                text.push_str(value);
            }
        }
    }
    AntigravityAttemptFailure {
        transient_503: !matches!(error["code"].as_i64(), Some(-32602..=-32600)) && upstream_unavailable(status, &text),
        inner_attempts: count_rpc_attempts(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn acp_503_counts_inner_attempts_and_unknown_takes_precedence() {
        for key in ["status", "http_status", "upstream_status", "httpStatusCode"] {
            let error = json!({"code":-32603,"message":"Internal error","data":{(key):503,"retry_count":1}});
            assert_eq!(
                rpc_failure(&error),
                AntigravityAttemptFailure {
                    transient_503: true,
                    inner_attempts: InnerAttemptCount::Known(2)
                }
            );
        }
        for data in [
            json!({"attempts":null}),
            json!({"attempts":"unknown"}),
            json!({"cli_attempts_unknown":true,"attempts":2}),
        ] {
            assert_eq!(
                rpc_failure(&json!({"message":"service unavailable","data":data})).inner_attempts,
                InnerAttemptCount::Unknown
            );
        }
        assert!(!rpc_failure(&json!({"message":"HTTP 503 Service Unavailable","data":{"status":401}})).transient_503);
        assert!(rpc_failure(&json!({"code":-32000,"message":"Server error","data":{"status":503}})).transient_503);
        assert!(!rpc_failure(&json!({"code":-32000,"message":"authentication required (HTTP 503)"})).transient_503);
        assert!(!rpc_failure(&json!({"code":-32602,"message":"overloaded"})).transient_503);
        assert!(!rpc_failure(&json!({"message":"invalid model (HTTP 503)"})).transient_503);
        assert!(
            !rpc_failure(&json!({"code":-32000,"message":"unknown model","data":{"status":503,"cli_attempts":1}}))
                .transient_503
        );
        assert!(
            !rpc_failure(
                &json!({"code":-32603,"message":"model rejected by upstream","data":{"httpStatusCode":503,"cli_attempts":1}})
            )
            .transient_503
        );
    }
}
