use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

pub type AcpResult<T> = Result<T, AcpError>;

pub const STREAM_READING_EOF_DRIVER_KIND: &str = "stream_reading_eof";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamEofMetadata {
    pub pre_answer: bool,
    pub has_prior_done: Option<bool>,
    pub repeated_stream_eof: bool,
    pub had_checkpoint_since_prev: bool,
}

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

    /// Returns `true` when this error represents a non-HTTP upstream SSE/stream reading EOF
    /// (such as Antigravity's `stream reading error: ... unexpected EOF` or
    /// `generating and executing: unexpected EOF`), excluding HTTP API errors, idle timeouts,
    /// context overflows, auth/quota/verification errors, and JSON-RPC protocol errors.
    pub fn is_stream_reading_eof(&self) -> bool {
        if self.is_context_overflow() {
            return false;
        }
        match self {
            Self::Driver(details) => {
                if details
                    .kind
                    .trim()
                    .eq_ignore_ascii_case(STREAM_READING_EOF_DRIVER_KIND)
                {
                    return true;
                }
                if details.code.is_some_and(|code| (400..=599).contains(&code)) {
                    return false;
                }
                if let Some(data) = details.data.as_ref()
                    && (has_any_http_status(data, 0)
                        || has_non_eof_structured_signal(data, 0)
                        || has_stream_eof_exclusion_in_value(data, 0))
                {
                    return false;
                }
                if has_stream_eof_exclusion_in_text(&details.message) {
                    return false;
                }
                is_stream_reading_eof_text(&details.message)
                    || details
                        .data
                        .as_ref()
                        .is_some_and(|data| has_stream_reading_eof_in_value(data, 0))
            }
            Self::Rpc(details) => is_stream_reading_eof_rpc_payload(
                details.code,
                &details.message,
                details.data.as_ref(),
            ),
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

    pub fn stream_eof_metadata(&self) -> Option<StreamEofMetadata> {
        if !self.is_stream_reading_eof() {
            return None;
        }
        let mut meta = StreamEofMetadata::default();
        if let Self::Driver(details) = self
            && let Some(obj) = details.data.as_ref().and_then(Value::as_object)
        {
            meta.pre_answer = obj
                .get("preAnswer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            meta.has_prior_done = obj.get("hasPriorDone").and_then(Value::as_bool);
            meta.repeated_stream_eof = obj
                .get("repeatedStreamEof")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            meta.had_checkpoint_since_prev = obj
                .get("hadCheckpointSincePrev")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        Some(meta)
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
    if is_stream_reading_eof_rpc_payload(details.code, &details.message, details.data.as_ref()) {
        return true;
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

const NON_OVERFLOW_STRUCTURED_CODES: &[&str] = &[
    "rate_limit_exceeded",
    "rate_limit_error",
    "overloaded_error",
    "service_unavailable",
    "insufficient_quota",
    "usage_limit_exceeded",
    "usagelimitexceeded",
    "unauthorized",
    "authentication_error",
    "forbidden",
    "permission_denied",
    "invalid_api_key",
    "server_error",
    "internal_error",
    "internal_server_error",
    "timeout",
    "request_timeout",
    "request_timeout_error",
];

fn is_non_overflow_http_status_code(status: i64) -> bool {
    matches!(status, 401 | 403 | 408 | 425 | 429) || (500..=599).contains(&status)
}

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
        if has_non_overflow_http_status(data, 0) || has_non_overflow_structured_signal(data, 0) {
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
    if let Some(code) = details.code
        && is_non_overflow_http_status_code(code)
    {
        return false;
    }
    if let Some(data) = details.data.as_ref() {
        if has_non_overflow_http_status(data, 0) || has_non_overflow_structured_signal(data, 0) {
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
        if let Some(status) = obj.get(key).and_then(Value::as_i64)
            && is_non_overflow_http_status_code(status)
        {
            return true;
        }
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_non_overflow_http_status(nested, depth + 1)
        {
            return true;
        }
    }
    if let Some(info) = obj.get("codexErrorInfo") {
        if has_non_overflow_http_status(info, depth + 1) {
            return true;
        }
        if let Some(info_obj) = info.as_object() {
            for variant_value in info_obj.values() {
                if has_non_overflow_http_status(variant_value, depth + 1) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_non_overflow_structured_signal(value: &Value, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    if let Some(text) = value.as_str() {
        let lower = text.trim().to_ascii_lowercase();
        return NON_OVERFLOW_STRUCTURED_CODES.contains(&lower.as_str());
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.contains_key("authMethods") {
        return true;
    }
    for key in ["code", "type", "reason"] {
        if let Some(code) = obj.get(key).and_then(Value::as_str) {
            let lower = code.trim().to_ascii_lowercase();
            if NON_OVERFLOW_STRUCTURED_CODES.contains(&lower.as_str()) {
                return true;
            }
        }
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_non_overflow_structured_signal(nested, depth + 1)
        {
            return true;
        }
    }
    if let Some(info) = obj.get("codexErrorInfo") {
        if has_non_overflow_structured_signal(info, depth + 1) {
            return true;
        }
        if let Some(info_obj) = info.as_object() {
            for (variant_name, variant_value) in info_obj {
                let lower = variant_name.trim().to_ascii_lowercase();
                if NON_OVERFLOW_STRUCTURED_CODES.contains(&lower.as_str())
                    || has_non_overflow_structured_signal(variant_value, depth + 1)
                {
                    return true;
                }
            }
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

fn has_non_overflow_http_status_in_text(normalized: &str) -> bool {
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    for (idx, raw_token) in tokens.iter().enumerate() {
        let clean =
            raw_token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':'));
        if let Some((key, val)) = clean.split_once('=').or_else(|| clean.split_once(':'))
            && matches!(
                key,
                "status" | "status_code" | "http_status" | "http_status_code"
            )
            && let Ok(code) = val.parse::<i64>()
            && is_non_overflow_http_status_code(code)
        {
            return true;
        }
        let Ok(code) = clean.parse::<i64>() else {
            continue;
        };
        if !is_non_overflow_http_status_code(code) {
            continue;
        }
        let prev = idx
            .checked_sub(1)
            .map(|i| tokens[i].trim_matches(|c: char| matches!(c, '(' | '[' | ':' | '=')));
        let prev2 = idx
            .checked_sub(2)
            .map(|i| tokens[i].trim_matches(|c: char| matches!(c, '(' | '[' | ':' | '=')));
        let preceded_by_http_cue = prev.is_some_and(|p| {
            p == "http"
                || p.starts_with("http/")
                || p == "status"
                || p == "returned"
                || p == "cloudflare"
                || (p == "code" && prev2 == Some("status"))
        });
        if preceded_by_http_cue {
            return true;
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
        if has_non_overflow_http_status(&parsed, 0)
            || has_non_overflow_structured_signal(&parsed, 0)
        {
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
    if has_non_overflow_http_status_in_text(&normalized)
        || normalized.contains("rate limit")
        || normalized.contains("rate_limit")
        || normalized.contains("too many requests")
        || normalized.contains("tokens per minute")
        || normalized.contains("per minute")
        || normalized.contains("quota exceeded")
        || normalized.contains("insufficient_quota")
        || normalized.contains("unauthorized")
        || normalized.contains("authentication")
        || normalized.contains("invalid api key")
        || normalized.contains("invalid_api_key")
        || normalized.contains("forbidden")
        || normalized.contains("permission_denied")
        || normalized.contains("billing")
        || normalized.contains("service unavailable")
        || normalized.contains("temporarily unavailable")
        || normalized.contains("overloaded")
        || normalized.contains("bad gateway")
        || normalized.contains("gateway timeout")
        || normalized.contains("request timeout")
        || normalized.contains("internal server error")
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

fn has_any_http_status(value: &Value, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in ["status", "httpStatusCode", "statusCode", "http_status_code"] {
        if let Some(status) = obj.get(key).and_then(Value::as_i64)
            && (400..=599).contains(&status)
        {
            return true;
        }
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_any_http_status(nested, depth + 1)
        {
            return true;
        }
    }
    if let Some(info) = obj.get("codexErrorInfo") {
        if has_any_http_status(info, depth + 1) {
            return true;
        }
        if let Some(info_obj) = info.as_object() {
            for variant_value in info_obj.values() {
                if has_any_http_status(variant_value, depth + 1) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn is_stream_reading_eof_rpc_payload(
    code: i64,
    message: &str,
    data: Option<&Value>,
) -> bool {
    if matches!(code, -32700 | -32600 | -32601 | -32602) {
        return false;
    }
    if is_context_overflow_rpc_payload(code, message, data) {
        return false;
    }
    if let Some(data) = data
        && (has_any_http_status(data, 0)
            || has_non_eof_structured_signal(data, 0)
            || has_stream_eof_exclusion_in_value(data, 0))
    {
        return false;
    }
    if has_stream_eof_exclusion_in_text(message) {
        return false;
    }
    is_stream_reading_eof_text(message)
        || data.is_some_and(|value| has_stream_reading_eof_in_value(value, 0))
}

fn has_non_eof_structured_signal(value: &Value, depth: usize) -> bool {
    if depth == 0 && ads_native::is_transient_upstream_payload(value).is_some() {
        return true;
    }
    has_non_overflow_structured_signal(value, depth)
}

fn has_stream_eof_exclusion_in_value(value: &Value, depth: usize) -> bool {
    if depth >= 6 {
        return false;
    }
    if let Some(text) = value.as_str() {
        return has_stream_eof_exclusion_in_text_inner(text, depth + 1);
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in ["message", "detail", "error_description"] {
        if let Some(text) = obj.get(key).and_then(Value::as_str)
            && has_stream_eof_exclusion_in_text_inner(text, depth + 1)
        {
            return true;
        }
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_stream_eof_exclusion_in_value(nested, depth + 1)
        {
            return true;
        }
    }
    false
}

fn has_stream_reading_eof_in_value(value: &Value, depth: usize) -> bool {
    if depth >= 6 {
        return false;
    }
    if let Some(text) = value.as_str() {
        return is_stream_reading_eof_text(text);
    }
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in ["message", "detail", "error_description"] {
        if let Some(text) = obj.get(key).and_then(Value::as_str)
            && has_stream_eof_exclusion_in_text_inner(text, depth + 1)
        {
            return false;
        }
    }
    if let Some(message) = obj.get("message").and_then(Value::as_str)
        && is_stream_reading_eof_text(message)
    {
        return true;
    }
    for nested_key in ["error", "data", "additionalDetails"] {
        if let Some(nested) = obj.get(nested_key)
            && has_stream_reading_eof_in_value(nested, depth + 1)
        {
            return true;
        }
    }
    false
}

fn has_any_http_status_in_text(normalized: &str) -> bool {
    if normalized.contains("api error:")
        || normalized.contains("api_error:")
        || [
            "400 bad request",
            "401 unauthorized",
            "402 payment required",
            "403 forbidden",
            "404 not found",
            "408 request timeout",
            "425 too early",
            "429 too many requests",
            "500 internal server error",
            "502 bad gateway",
            "503 service unavailable",
            "504 gateway timeout",
            "520 web server",
            "521 web server",
            "522 connection timed out",
            "523 origin is unreachable",
            "524 a timeout occurred",
        ]
        .iter()
        .any(|phrase| normalized.contains(phrase))
    {
        return true;
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    for (idx, raw_token) in tokens.iter().enumerate() {
        let clean =
            raw_token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':'));
        if let Some((key, val)) = clean.split_once('=').or_else(|| clean.split_once(':'))
            && matches!(
                key,
                "status" | "status_code" | "http_status" | "http_status_code" | "code"
            )
            && let Ok(code) = val.parse::<i64>()
            && (400..=599).contains(&code)
        {
            return true;
        }
        let Ok(code) = clean.parse::<i64>() else {
            continue;
        };
        if !(400..=599).contains(&code) {
            continue;
        }
        let prev = idx
            .checked_sub(1)
            .map(|i| tokens[i].trim_matches(|c: char| matches!(c, '(' | '[' | ':' | '=')));
        let prev2 = idx
            .checked_sub(2)
            .map(|i| tokens[i].trim_matches(|c: char| matches!(c, '(' | '[' | ':' | '=')));
        let preceded_by_http_cue = prev.is_some_and(|p| {
            p == "http"
                || p.starts_with("http/")
                || p == "status"
                || p == "returned"
                || p == "cloudflare"
                || (p == "code" && matches!(prev2, Some("status" | "http" | "error")))
        });
        if preceded_by_http_cue {
            return true;
        }
    }
    false
}

fn has_stream_eof_exclusion_in_text(message: &str) -> bool {
    has_stream_eof_exclusion_in_text_inner(message, 0)
}

fn has_stream_eof_exclusion_in_text_inner(message: &str, depth: usize) -> bool {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return false;
    }
    if depth < 4
        && trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        && (has_any_http_status(&parsed, 0)
            || has_non_eof_structured_signal(&parsed, 0)
            || has_stream_eof_exclusion_in_value(&parsed, depth + 1))
    {
        return true;
    }
    let normalized = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    normalized.contains("stream idle timeout")
        || has_any_http_status_in_text(&normalized)
        || [
            "unauthorized",
            "unauthenticated",
            "authentication",
            "invalid api key",
            "invalid_api_key",
            "forbidden",
            "permission_denied",
            "subscription_required",
            "quota exceeded",
            "insufficient_quota",
            "rate limit",
            "rate_limit",
            "too many requests",
            "bad gateway",
            "service unavailable",
            "gateway timeout",
            "internal server error",
            "overloaded_error",
        ]
        .iter()
        .any(|needle| normalized.contains(needle))
}

fn is_word_boundary_before(s: &str, idx: usize) -> bool {
    idx == 0
        || !s[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_eof_boundary_after(s: &str, end_idx: usize) -> bool {
    !s[end_idx..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
}

fn contains_stream_reading_eof_on_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    // Pattern 1: `stream reading error: [up to 256 chars] unexpected eof`
    // Do not require a leading word boundary because protobuf length-delimited strings may place
    // an ASCII varint length byte (for example `0x41` = 'A') immediately before the text.
    let prefix = "stream reading error:";
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(prefix) {
        let start = search_from + rel;
        let after_prefix = &lower[start + prefix.len()..];
        let window_end = after_prefix
            .char_indices()
            .nth(256 + "unexpected eof".len())
            .map_or(after_prefix.len(), |(idx, _)| idx);
        let window = &after_prefix[..window_end];
        let mut eof_from = 0usize;
        while let Some(eof_rel) = window[eof_from..].find("unexpected eof") {
            let eof_start = eof_from + eof_rel;
            let eof_end = eof_start + "unexpected eof".len();
            let before_chars = window[..eof_start].chars().count();
            if before_chars <= 256
                && is_word_boundary_before(window, eof_start)
                && is_eof_boundary_after(after_prefix, eof_end)
            {
                return true;
            }
            eof_from = eof_end;
        }
        search_from = start + prefix.len();
    }

    // Pattern 2: `generating and executing: unexpected eof` (API-key / executor stream drop)
    let compact_ws = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let exec_needle = "generating and executing: unexpected eof";
    let mut exec_from = 0usize;
    while let Some(rel) = compact_ws[exec_from..].find(exec_needle) {
        let start = exec_from + rel;
        let end = start + exec_needle.len();
        if is_eof_boundary_after(&compact_ws, end) {
            return true;
        }
        exec_from = end;
    }

    false
}

/// Classifies whether an error message or Antigravity session error step payload represents a
/// non-HTTP upstream stream reading EOF (`stream reading error: ... unexpected EOF` or
/// `generating and executing: unexpected EOF`).
pub(crate) fn is_stream_reading_eof_text(message: &str) -> bool {
    let trimmed = message.trim();
    if trimmed.is_empty() || has_stream_eof_exclusion_in_text(trimmed) {
        return false;
    }
    trimmed.lines().any(contains_stream_reading_eof_on_line)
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

        // Regression guards: externally-tagged Codex error payloads, structured non-overflow codes,
        // DriverErrorDetails HTTP status codes, and plaintext HTTP 401/403/429/5xx messages.
        let codex_nested_429 = AcpError::rpc(
            "session/prompt",
            -32000,
            "token limit exceeded",
            Some(json!({
                "error": {
                    "codexErrorInfo": {
                        "responseStreamFailed": { "httpStatusCode": 429 }
                    }
                }
            })),
        );
        assert!(!codex_nested_429.is_context_overflow());
        assert!(codex_nested_429.is_retryable());

        let codex_nested_401 = AcpError::rpc(
            "session/prompt",
            -32000,
            "context window exceeded",
            Some(json!({
                "error": {
                    "codexErrorInfo": {
                        "unauthorized": { "httpStatusCode": 401 }
                    }
                }
            })),
        );
        assert!(!codex_nested_401.is_context_overflow());
        assert!(!codex_nested_401.is_retryable());

        for structured_non_overflow in [
            json!({ "error": { "code": "rate_limit_exceeded" } }),
            json!({ "error": { "type": "overloaded_error" } }),
            json!({ "error": { "code": "insufficient_quota" } }),
            json!({ "codexErrorInfo": "usageLimitExceeded" }),
            json!({ "error": { "code": "authentication_error" } }),
            json!({ "authMethods": [{ "id": "oauth" }] }),
        ] {
            let err = AcpError::rpc(
                "session/prompt",
                -32000,
                "token limit exceeded",
                Some(structured_non_overflow.clone()),
            );
            assert!(
                !err.is_context_overflow(),
                "structured non-overflow must not classify as overflow: {structured_non_overflow}"
            );
        }

        // OpenAI/Anthropic pair `type: "invalid_request_error"` with `code: "context_length_exceeded"`.
        let paired_invalid_request = AcpError::rpc(
            "session/prompt",
            -32000,
            "prompt is too long",
            Some(json!({
                "status": 400,
                "error": { "type": "invalid_request_error", "code": "context_length_exceeded" }
            })),
        );
        assert!(paired_invalid_request.is_context_overflow());
        assert!(!paired_invalid_request.is_retryable());

        let driver_429 = AcpError::driver(DriverErrorDetails {
            driver_id: "codex".to_string(),
            kind: "transient".to_string(),
            code: Some(429),
            message: "token limit exceeded".to_string(),
            retryable: true,
            data: None,
        });
        assert!(!driver_429.is_context_overflow());
        assert!(driver_429.is_retryable());

        for plaintext_non_overflow in [
            "HTTP 429: token limit exceeded",
            "HTTP/1.1 503 Service Unavailable: context window exceeded",
            "status code 502: maximum context length",
            "status=401 prompt is too long",
            "403 forbidden: prompt is too long",
            "upstream overloaded: too many tokens",
        ] {
            let err = AcpError::rpc("session/prompt", -32000, plaintext_non_overflow, None);
            assert!(
                !err.is_context_overflow(),
                "plaintext non-overflow status must not classify as overflow: {plaintext_non_overflow}"
            );
        }

        // Ensure trace IDs with 5xx digits do not suppress genuine context overflows.
        let overflow_with_trace = AcpError::rpc(
            "session/prompt",
            -32000,
            "prompt is too long (request_id=trace-503)",
            None,
        );
        assert!(overflow_with_trace.is_context_overflow());
        assert!(!overflow_with_trace.is_retryable());
    }

    #[test]
    fn classifies_stream_reading_eof_and_excludes_http_and_non_stream_errors() {
        for matched in [
            "stream reading error: unexpected EOF",
            "There was a network issue connecting to the server, please try again.\nstream reading error: http2: unexpected EOF",
            "agent executor error: generating and executing: unexpected EOF",
            // Protobuf wire bytes adjacent to start/end (`0x41` length byte before, `0x32` tag after).
            "Astream reading error: unexpected EOF2",
            "There was a network issue.\x12>agent executor error: generating and executing: unexpected EOF2",
        ] {
            let err = AcpError::rpc("session/prompt", -32603, matched, None);
            assert!(
                err.is_stream_reading_eof(),
                "expected stream reading EOF match for: {matched:?}"
            );
            assert!(err.is_retryable());
        }

        // Nested message in RPC data payload also matches when no HTTP status is present
        // and stays consistent with `is_retryable()`.
        let nested_rpc = AcpError::rpc(
            "session/prompt",
            -32000,
            "upstream stream dropped",
            Some(json!({ "error": { "message": "stream reading error: unexpected EOF" } })),
        );
        assert!(nested_rpc.is_stream_reading_eof());
        assert!(nested_rpc.is_retryable());

        // HTTP status or auth failure in top-level message must reject even when nested data quotes stream EOF.
        let http_msg_with_nested_eof = AcpError::rpc(
            "session/prompt",
            -32603,
            "HTTP 502 Bad Gateway",
            Some(json!({ "error": { "message": "stream reading error: unexpected EOF" } })),
        );
        assert!(!http_msg_with_nested_eof.is_stream_reading_eof());
        assert!(http_msg_with_nested_eof.is_retryable());

        let auth_msg_with_nested_eof = AcpError::rpc(
            "session/prompt",
            -32000,
            "401 Unauthorized",
            Some(json!({ "error": { "message": "stream reading error: unexpected EOF" } })),
        );
        assert!(!auth_msg_with_nested_eof.is_stream_reading_eof());
        assert!(!auth_msg_with_nested_eof.is_retryable());

        // JSON-encoded HTTP/auth message strings must be excluded (and 401 must remain non-retryable).
        let json_401_msg = AcpError::rpc(
            "session/prompt",
            -32000,
            r#"{"status":401,"message":"stream reading error: unexpected EOF"}"#,
            None,
        );
        assert!(!json_401_msg.is_stream_reading_eof());
        assert!(!json_401_msg.is_retryable());

        let json_502_msg = AcpError::rpc(
            "session/prompt",
            -32000,
            r#"{"status":502,"message":"stream reading error: unexpected EOF"}"#,
            None,
        );
        assert!(!json_502_msg.is_stream_reading_eof());
        assert!(json_502_msg.is_retryable());

        // Permanent structured codes in Rpc.data (such as invalid_request_error / model_not_found)
        // must stay non-retryable and must not match stream reading EOF.
        let invalid_req_data = AcpError::rpc(
            "session/prompt",
            -32000,
            "stream reading error: unexpected EOF",
            Some(json!({ "error": { "type": "invalid_request_error" } })),
        );
        assert!(!invalid_req_data.is_stream_reading_eof());
        assert!(!invalid_req_data.is_retryable());

        let model_not_found_data = AcpError::rpc(
            "session/prompt",
            -32000,
            "request rejected",
            Some(json!({
                "error": {
                    "code": "model_not_found",
                    "message": "stream reading error: unexpected EOF"
                }
            })),
        );
        assert!(!model_not_found_data.is_stream_reading_eof());
        assert!(!model_not_found_data.is_retryable());

        // Parent object in Rpc.data with an excluded message must abort nested EOF matching.
        let parent_excluded_nested_eof = AcpError::rpc(
            "session/prompt",
            -32000,
            "upstream failure",
            Some(json!({
                "message": "401 Unauthorized",
                "error": { "message": "stream reading error: unexpected EOF" }
            })),
        );
        assert!(!parent_excluded_nested_eof.is_stream_reading_eof());

        // Boundary check past the 256-char window must inspect the unsliced suffix.
        let pad = format!("{} ", "x".repeat(255));
        let past_window_non_boundary = format!("stream reading error:{pad}unexpected EOFa");
        assert!(
            !AcpError::rpc("session/prompt", -32603, past_window_non_boundary, None)
                .is_stream_reading_eof()
        );

        // Driver error with structured metadata exposes exact fields.
        let driver_eof = AcpError::driver(DriverErrorDetails {
            driver_id: "agy".to_string(),
            kind: STREAM_READING_EOF_DRIVER_KIND.to_string(),
            code: None,
            message: "stream reading error: unexpected EOF".to_string(),
            retryable: true,
            data: Some(json!({
                "preAnswer": true,
                "hasPriorDone": true,
                "repeatedStreamEof": true,
                "hadCheckpointSincePrev": false,
            })),
        });
        assert!(driver_eof.is_stream_reading_eof());
        assert_eq!(
            driver_eof.stream_eof_metadata(),
            Some(StreamEofMetadata {
                pre_answer: true,
                has_prior_done: Some(true),
                repeated_stream_eof: true,
                had_checkpoint_since_prev: false,
            })
        );

        // HTTP status errors quoting stream reading EOF (including bare statuses and plain-text
        // auth/quota errors), idle timeouts, connect EOFs, and protocol errors must NOT match.
        for rejected in [
            "HTTP 502 Bad Gateway: stream reading error: unexpected EOF",
            "502 Bad Gateway: stream reading error: unexpected EOF",
            "503 Service Unavailable: stream reading error: unexpected EOF",
            "429 Too Many Requests: stream reading error: unexpected EOF",
            "401 Unauthorized: stream reading error: unexpected EOF",
            "403 Forbidden: stream reading error: unexpected EOF",
            "unauthorized: stream reading error: unexpected EOF",
            "authentication failed: stream reading error: unexpected EOF",
            "quota exceeded: stream reading error: unexpected EOF",
            "HTTP/1.1 503 Service Unavailable: generating and executing: unexpected EOF",
            "status_code=500 stream reading error: unexpected EOF",
            "API error: 400 stream reading error: unexpected EOF",
            "request failed: stream idle timeout",
            "request failed: unexpected EOF",
            "stream reading error: unexpected EOFOO",
        ] {
            let err = AcpError::rpc("session/prompt", -32603, rejected, None);
            assert!(
                !err.is_stream_reading_eof(),
                "must NOT classify as stream reading EOF: {rejected:?}"
            );
        }

        let rpc_with_http_status_data = AcpError::rpc(
            "session/prompt",
            -32603,
            "stream reading error: unexpected EOF",
            Some(json!({ "status": 502 })),
        );
        assert!(!rpc_with_http_status_data.is_stream_reading_eof());

        let invalid_params = AcpError::rpc(
            "session/prompt",
            -32602,
            "stream reading error: unexpected EOF",
            None,
        );
        assert!(!invalid_params.is_stream_reading_eof());
        assert!(
            !AcpError::Transport("stream reading error: unexpected EOF".to_string())
                .is_stream_reading_eof()
        );
        assert!(!AcpError::Cancelled.is_stream_reading_eof());
    }
}
