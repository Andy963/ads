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

    pub fn is_retryable(&self) -> bool {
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
}
