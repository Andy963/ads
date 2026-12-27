use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

pub type AcpResult<T> = Result<T, AcpError>;

#[derive(Debug, Clone, PartialEq)]
pub struct RpcErrorDetails {
    pub method: String,
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriverErrorDetails {
    pub driver_id: String,
    pub kind: String,
    pub code: Option<i64>,
    pub message: String,
    pub retryable: bool,
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationRequiredDetails {
    pub method: String,
    pub code: Option<i64>,
    pub message: String,
    pub url: String,
    pub link_text: Option<String>,
    pub learn_more_url: Option<String>,
    pub detected_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaExhaustedDetails {
    pub method: String,
    pub code: Option<i64>,
    pub message: String,
    pub reset_after_ms: Option<i64>,
    pub reset_at_ms: Option<i64>,
    pub detected_at: Option<i64>,
}

#[derive(Debug, Clone, Error)]
pub enum AcpError {
    #[error("failed to spawn ACP subprocess: {0}")]
    Spawn(String),
    #[error("ACP transport error: {0}")]
    Transport(String),
    #[error("ACP received malformed JSON-RPC frame ({reason}): {line}")]
    MalformedFrame { line: String, reason: String },
    #[error("ACP request \"{method}\" timed out after {}ms", timeout.as_millis())]
    Timeout { method: String, timeout: Duration },
    #[error("ACP RPC error on \"{}\" ({}): {}", .0.method, .0.code, .0.message)]
    Rpc(Box<RpcErrorDetails>),
    #[error("ACP authentication required on \"{}\" ({}): {}", .0.method, .0.code, .0.message)]
    AuthenticationRequired(Box<RpcErrorDetails>),
    #[error("{}", .0.message)]
    VerificationRequired(Box<VerificationRequiredDetails>),
    #[error("{}", .0.message)]
    QuotaExhausted(Box<QuotaExhaustedDetails>),
    #[error("ACP driver \"{}\" error ({}): {}", .0.driver_id, .0.kind, .0.message)]
    Driver(Box<DriverErrorDetails>),
    #[error("ACP subprocess closed (exit={exit_code:?}, graceful={graceful})")]
    Closed {
        exit_code: Option<i32>,
        graceful: bool,
        stderr_tail: Option<String>,
    },
    #[error("ACP invalid response for \"{method}\": {message}")]
    InvalidResponse { method: String, message: String },
    #[error("ACP capability not supported: {0}")]
    UnsupportedCapability(String),
    #[error("ACP invalid session state: {0}")]
    InvalidState(String),
    #[error("ACP operation cancelled")]
    Cancelled,
}

impl AcpError {
    pub fn rpc(
        method: impl Into<String>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self::Rpc(Box::new(RpcErrorDetails {
            method: method.into(),
            code,
            message: message.into(),
            data,
        }))
    }

    pub fn authentication_required(
        method: impl Into<String>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self::AuthenticationRequired(Box::new(RpcErrorDetails {
            method: method.into(),
            code,
            message: message.into(),
            data,
        }))
    }

    pub fn verification_required(details: VerificationRequiredDetails) -> Self {
        Self::VerificationRequired(Box::new(details))
    }

    pub fn quota_exhausted(details: QuotaExhaustedDetails) -> Self {
        Self::QuotaExhausted(Box::new(details))
    }

    pub fn driver(details: DriverErrorDetails) -> Self {
        Self::Driver(Box::new(details))
    }

    pub fn is_graceful_close(&self) -> bool {
        matches!(self, Self::Closed { graceful: true, .. })
    }

    pub fn is_auth_required(&self) -> bool {
        matches!(self, Self::AuthenticationRequired(_))
    }

    pub fn is_verification_required(&self) -> bool {
        matches!(self, Self::VerificationRequired(_))
    }

    pub fn verification_details(&self) -> Option<&VerificationRequiredDetails> {
        match self {
            Self::VerificationRequired(details) => Some(details),
            _ => None,
        }
    }

    pub fn is_quota_exhausted(&self) -> bool {
        matches!(self, Self::QuotaExhausted(_))
    }

    pub fn quota_exhausted_details(&self) -> Option<&QuotaExhaustedDetails> {
        match self {
            Self::QuotaExhausted(details) => Some(details),
            _ => None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_malformed_frame(&self) -> bool {
        matches!(self, Self::MalformedFrame { .. })
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    pub fn is_context_overflow(&self) -> bool {
        match self {
            Self::Rpc(details) => is_context_overflow_rpc_error(details),
            Self::Driver(details) => is_context_overflow_driver_error(details),
            Self::Spawn(_)
            | Self::Transport(_)
            | Self::MalformedFrame { .. }
            | Self::Timeout { .. }
            | Self::AuthenticationRequired(_)
            | Self::VerificationRequired(_)
            | Self::QuotaExhausted(_)
            | Self::Closed { .. }
            | Self::InvalidResponse { .. }
            | Self::UnsupportedCapability(_)
            | Self::InvalidState(_)
            | Self::Cancelled => false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        if self.is_context_overflow() {
            return false;
        }
        match self {
            Self::Transport(_) => true,
            Self::Closed { graceful, .. } => !graceful,
            Self::Driver(details) => details.retryable,
            Self::Rpc(details) => is_retryable_rpc_error(details),
            Self::Spawn(_)
            | Self::MalformedFrame { .. }
            | Self::Timeout { .. }
            | Self::AuthenticationRequired(_)
            | Self::VerificationRequired(_)
            | Self::QuotaExhausted(_)
            | Self::InvalidResponse { .. }
            | Self::UnsupportedCapability(_)
            | Self::InvalidState(_)
            | Self::Cancelled => false,
        }
    }
}

fn is_retryable_rpc_error(details: &RpcErrorDetails) -> bool {
    // Standard JSON-RPC parse/protocol/method/param errors are permanent.
    if matches!(details.code, -32700 | -32600 | -32601 | -32602) {
        return false;
    }
    if let Some(data) = details.data.as_ref()
        && let Some(decision) = ads_native::is_transient_upstream_payload(data)
    {
        return decision;
    }
    ads_native::is_transient_upstream_model_error(&details.message)
}

const CONTEXT_OVERFLOW_CODES: &[&str] = &[
    "context_length_exceeded",
    "context_window_exceeded",
    "contextwindowexceeded",
    "prompt_too_long",
    "context_overflow",
];

fn is_context_overflow_rpc_error(details: &RpcErrorDetails) -> bool {
    is_context_overflow_rpc_payload(details.code, &details.message, details.data.as_ref())
}

pub(crate) fn is_context_overflow_rpc_payload(
    code: i64,
    message: &str,
    data: Option<&Value>,
) -> bool {
    // Standard JSON-RPC parse/request/method errors are never upstream context overflows.
    if matches!(code, -32700 | -32600 | -32601) {
        return false;
    }
    if let Some(data) = data {
        if has_non_overflow_http_status(data, 0) {
            return false;
        }
        if has_structured_context_overflow(data, 0) {
            return true;
        }
    }
    is_context_overflow_message(message)
}

fn is_context_overflow_driver_error(details: &DriverErrorDetails) -> bool {
    let kind_norm = details.kind.trim().to_ascii_lowercase();
    if CONTEXT_OVERFLOW_CODES.contains(&kind_norm.as_str()) {
        return true;
    }
    if let Some(data) = details.data.as_ref() {
        if has_non_overflow_http_status(data, 0) {
            return false;
        }
        if has_structured_context_overflow(data, 0) {
            return true;
        }
    }
    is_context_overflow_message(&details.message)
}

fn has_non_overflow_http_status(value: &Value, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in ["status", "httpStatusCode", "statusCode", "http_status_code"] {
        if let Some(status) = obj.get(key).and_then(Value::as_u64)
            && (matches!(status, 401 | 403 | 429) || (500..=599).contains(&status))
        {
            return true;
        }
    }
    for nested_key in ["error", "data", "additionalDetails", "codexErrorInfo"] {
        if let Some(nested) = obj.get(nested_key)
            && has_non_overflow_http_status(nested, depth + 1)
        {
            return true;
        }
    }
    false
}

fn has_structured_context_overflow(value: &Value, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    if let Some(text) = value.as_str() {
        let lower = text.trim().to_ascii_lowercase();
        return CONTEXT_OVERFLOW_CODES.contains(&lower.as_str())
            || is_context_overflow_message(text);
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in ["code", "type", "reason"] {
        if let Some(code) = obj.get(key).and_then(Value::as_str) {
            let lower = code.trim().to_ascii_lowercase();
            if CONTEXT_OVERFLOW_CODES.contains(&lower.as_str()) {
                return true;
            }
        }
    }
    if let Some(msg) = obj.get("message").and_then(Value::as_str)
        && is_context_overflow_message(msg)
    {
        return true;
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_structured_context_overflow(nested, depth + 1)
        {
            return true;
        }
    }
    if let Some(info) = obj.get("codexErrorInfo") {
        if has_structured_context_overflow(info, depth + 1) {
            return true;
        }
        if let Some(info_obj) = info.as_object() {
            for (variant_name, variant_value) in info_obj {
                let lower = variant_name.trim().to_ascii_lowercase();
                if CONTEXT_OVERFLOW_CODES.contains(&lower.as_str())
                    || has_structured_context_overflow(variant_value, depth + 1)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_context_overflow_message(message: &str) -> bool {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        if has_non_overflow_http_status(&parsed, 0) {
            return false;
        }
        if has_structured_context_overflow(&parsed, 0) {
            return true;
        }
    }
    let normalized = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized.contains("rate limit")
        || normalized.contains("rate_limit")
        || normalized.contains("too many requests")
        || normalized.contains("tokens per minute")
        || normalized.contains("per minute")
        || normalized.contains("quota exceeded")
        || normalized.contains("insufficient_quota")
        || normalized.contains("unauthorized")
        || normalized.contains("authentication")
        || normalized.contains("invalid api key")
        || normalized.contains("billing")
    {
        return false;
    }
    [
        "context_length_exceeded",
        "context_window_exceeded",
        "contextwindowexceeded",
        "maximum context length",
        "context window exceeded",
        "exceeds the context window",
        "exceeded the context window",
        "exceeds the model's context",
        "exceeds the maximum context",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input token count exceeds",
        "input tokens exceed",
        "conversation is too long",
        "maximum prompt length",
        "exceeds maximum number of tokens",
        "exceeds the maximum number of tokens",
        "too many tokens",
        "token limit exceeded",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_retryable_and_permanent_acp_errors() {
        assert!(AcpError::Transport("broken pipe".to_string()).is_retryable());
        assert!(
            AcpError::Closed {
                exit_code: Some(1),
                graceful: false,
                stderr_tail: None,
            }
            .is_retryable()
        );
        assert!(
            !AcpError::Closed {
                exit_code: Some(0),
                graceful: true,
                stderr_tail: None,
            }
            .is_retryable()
        );
        assert!(
            AcpError::driver(DriverErrorDetails {
                driver_id: "agy".to_string(),
                kind: "transient".to_string(),
                code: None,
                message: "temporary error".to_string(),
                retryable: true,
                data: None,
            })
            .is_retryable()
        );
        assert!(
            !AcpError::driver(DriverErrorDetails {
                driver_id: "agy".to_string(),
                kind: "permanent".to_string(),
                code: None,
                message: "bad config".to_string(),
                retryable: false,
                data: None,
            })
            .is_retryable()
        );
        assert!(
            AcpError::rpc("session/prompt", -32000, "HTTP 429 Too Many Requests", None)
                .is_retryable()
        );
        assert!(
            AcpError::rpc("session/prompt", -32603, "HTTP 502 Bad Gateway", None).is_retryable()
        );
        assert!(
            AcpError::rpc(
                "session/prompt",
                -32000,
                "upstream failed",
                Some(json!({ "status": 503 })),
            )
            .is_retryable()
        );

        // Permanent JSON-RPC protocol/param errors and auth errors must never retry.
        assert!(
            !AcpError::rpc("session/prompt", -32602, "HTTP 429 Too Many Requests", None)
                .is_retryable()
        );
        assert!(!AcpError::rpc("session/prompt", -32601, "Method not found", None).is_retryable());
        assert!(
            !AcpError::rpc(
                "session/prompt",
                -32000,
                "HTTP 429 Too Many Requests",
                Some(json!({ "status": 401 })),
            )
            .is_retryable()
        );
        assert!(
            !AcpError::authentication_required("initialize", -32000, "login required", None)
                .is_retryable()
        );
        let verification_err = AcpError::verification_required(VerificationRequiredDetails {
            method: "session/prompt".to_string(),
            code: Some(-32000),
            message: "Verify your account to continue.".to_string(),
            url: "https://accounts.google.com/v3/signin/continue?plt=test".to_string(),
            link_text: Some("Verify your account".to_string()),
            learn_more_url: Some("https://support.google.com/accounts?p=al_alert".to_string()),
            detected_at: Some(1_700_000_000_000),
        });
        assert!(verification_err.is_verification_required());
        assert!(!verification_err.is_auth_required());
        assert!(!verification_err.is_retryable());
        assert_eq!(
            verification_err
                .verification_details()
                .map(|d| d.url.as_str()),
            Some("https://accounts.google.com/v3/signin/continue?plt=test")
        );
        let quota_err = AcpError::quota_exhausted(QuotaExhaustedDetails {
            method: "session/prompt".to_string(),
            code: Some(429),
            message: "Individual quota reached. Resets in 2h42m8s.".to_string(),
            reset_after_ms: Some(9_728_000),
            reset_at_ms: Some(1_700_009_728_000),
            detected_at: Some(1_700_000_000_000),
        });
        assert!(quota_err.is_quota_exhausted());
        assert!(!quota_err.is_retryable());
        assert_eq!(
            quota_err
                .quota_exhausted_details()
                .and_then(|d| d.reset_after_ms),
            Some(9_728_000)
        );
        assert!(!AcpError::Cancelled.is_retryable());
        assert!(
            !AcpError::Timeout {
                method: "session/prompt".to_string(),
                timeout: Duration::from_secs(5),
            }
            .is_retryable()
        );
        assert!(!AcpError::Spawn("not found".to_string()).is_retryable());
        assert!(!AcpError::UnsupportedCapability("load".to_string()).is_retryable());
        assert!(!AcpError::InvalidState("closed".to_string()).is_retryable());
    }

    #[test]
    fn classifies_context_overflow_errors_without_false_positives() {
        // Structured RPC codes (OpenAI, Anthropic, Codex).
        let openai_structured = AcpError::rpc(
            "session/prompt",
            -32000,
            "request failed",
            Some(json!({ "status": 400, "error": { "code": "context_length_exceeded" } })),
        );
        assert!(openai_structured.is_context_overflow());
        assert!(!openai_structured.is_retryable());

        let codex_structured = AcpError::rpc(
            "session/prompt",
            -32603,
            "turn failed",
            Some(json!({ "codexErrorInfo": { "ContextWindowExceeded": {} } })),
        );
        assert!(codex_structured.is_context_overflow());
        assert!(!codex_structured.is_retryable());

        // Provider message patterns (Anthropic, Gemini, OpenAI).
        for msg in [
            "This model's maximum context length is 128000 tokens. However, your messages resulted in 135000 tokens.",
            "prompt is too long: 210432 tokens > 200000 maximum",
            "The input token count exceeds the maximum number of tokens allowed (1048576).",
            "bad_response_status_code: bad response status code 400 (context window exceeded)",
        ] {
            let err = AcpError::rpc("session/prompt", -32000, msg, None);
            assert!(err.is_context_overflow(), "expected overflow for: {msg}");
            assert!(!err.is_retryable(), "overflow must not be retryable: {msg}");
        }

        // Driver error with explicit context_overflow kind or message.
        let driver_overflow = AcpError::driver(DriverErrorDetails {
            driver_id: "codex".to_string(),
            kind: "context_overflow".to_string(),
            code: Some(400),
            message: "session full".to_string(),
            retryable: true,
            data: None,
        });
        assert!(driver_overflow.is_context_overflow());
        assert!(!driver_overflow.is_retryable());

        // False-positive guards: rate limits (429/TPM), quota, auth, 5xx, timeouts, cancellation.
        assert!(
            !AcpError::rpc(
                "session/prompt",
                -32000,
                "Rate limit reached for tokens per minute (TPM): token limit exceeded",
                Some(json!({ "status": 429 })),
            )
            .is_context_overflow()
        );
        assert!(
            !AcpError::rpc(
                "session/prompt",
                -32000,
                "HTTP 429 Too Many Requests: too many tokens per minute",
                None,
            )
            .is_context_overflow()
        );
        assert!(
            !AcpError::rpc(
                "session/prompt",
                -32000,
                "context length exceeded on upstream proxy",
                Some(json!({ "status": 503 })),
            )
            .is_context_overflow()
        );
        assert!(
            !AcpError::rpc("session/prompt", -32601, "context_length_exceeded", None,)
                .is_context_overflow()
        );
        assert!(
            !AcpError::quota_exhausted(QuotaExhaustedDetails {
                method: "session/prompt".to_string(),
                code: Some(429),
                message: "Token limit exceeded for this quota window".to_string(),
                reset_after_ms: Some(60_000),
                reset_at_ms: None,
                detected_at: None,
            })
            .is_context_overflow()
        );
        assert!(
            !AcpError::authentication_required(
                "session/prompt",
                -32000,
                "unauthorized token limit exceeded",
                None,
            )
            .is_context_overflow()
        );
        assert!(!AcpError::Cancelled.is_context_overflow());
        assert!(!AcpError::Transport("prompt is too long".to_string()).is_context_overflow());
    }
}
