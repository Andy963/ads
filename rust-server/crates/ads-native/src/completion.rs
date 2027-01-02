use std::collections::BTreeMap;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Client;
use serde_json::{Map, Value, json};

use crate::{
    Cancellation, NativeCompletion, NativeCompletionRequest, NativeError, NativeProviderErrorKind,
    NativeResult, NativeTextDelta, NativeToolCall, NativeUsage, WireApi,
};

pub const NATIVE_STREAM_IDLE_TIMEOUT_ENV: &str = "ADS_NATIVE_STREAM_IDLE_TIMEOUT_MS";
pub const DEFAULT_NATIVE_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const HTTP_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_HTTP_ERROR_DETAIL_CHARS: usize = 240;
const MAX_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const SUPPORTED_FINISH_REASONS: [&str; 4] = ["stop", "length", "tool_calls", "content_filter"];

/// Resolves the per-chunk stream inactivity timeout for Native upstream HTTP requests.
/// Defaults to 10 minutes; set `ADS_NATIVE_STREAM_IDLE_TIMEOUT_MS=0` to disable.
pub fn resolve_native_stream_idle_timeout() -> Option<Duration> {
    std::env::var(NATIVE_STREAM_IDLE_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(Some(DEFAULT_NATIVE_STREAM_IDLE_TIMEOUT), |ms| {
            (ms > 0).then(|| Duration::from_millis(ms))
        })
}

pub(crate) fn effective_stream_idle_timeout(
    override_timeout: Option<Duration>,
) -> Option<Duration> {
    match override_timeout {
        Some(duration) if duration.is_zero() => None,
        Some(duration) => Some(duration),
        None => resolve_native_stream_idle_timeout(),
    }
}

pub(crate) fn upstream_http_client() -> NativeResult<&'static Client> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    let result = CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(Some(TCP_KEEPALIVE))
            .pool_idle_timeout(Some(POOL_IDLE_TIMEOUT))
            .build()
            .map_err(|error| error.to_string())
    });
    match result {
        Ok(client) => Ok(client),
        Err(error) => Err(NativeError::Io(error.clone())),
    }
}

pub(crate) async fn await_with_stream_idle_timeout<T, E, F, M>(
    future: F,
    idle_timeout: Option<Duration>,
    cancellation: &Cancellation,
    timeout_message: &str,
    map_error: M,
) -> NativeResult<T>
where
    F: Future<Output = Result<T, E>>,
    M: FnOnce(E) -> NativeError,
{
    if let Some(timeout) = idle_timeout {
        tokio::select! {
            _ = cancellation.cancelled() => Err(NativeError::Cancelled),
            result = tokio::time::timeout(timeout, future) => match result {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(map_error(error)),
                Err(_) => {
                    if cancellation.is_cancelled() {
                        Err(NativeError::Cancelled)
                    } else {
                        Err(NativeError::provider(
                            NativeProviderErrorKind::Transient,
                            format!(
                                "{timeout_message} after {}ms with no data",
                                timeout.as_millis()
                            ),
                        ))
                    }
                }
            },
        }
    } else {
        tokio::select! {
            _ = cancellation.cancelled() => Err(NativeError::Cancelled),
            result = future => result.map_err(map_error),
        }
    }
}

pub fn normalize_upstream_base_url(input: &str) -> NativeResult<String> {
    ads_state::normalize_upstream_base_url(input)
        .map_err(|error| NativeError::Configuration(error.to_string()))
}

pub async fn complete_native_model(
    request: &NativeCompletionRequest,
    cancellation: &Cancellation,
    on_delta: Option<NativeTextDelta>,
) -> NativeResult<NativeCompletion> {
    complete_native_model_with_thought(request, cancellation, on_delta, None).await
}

pub async fn complete_native_model_with_thought(
    request: &NativeCompletionRequest,
    cancellation: &Cancellation,
    on_delta: Option<NativeTextDelta>,
    on_thought: Option<NativeTextDelta>,
) -> NativeResult<NativeCompletion> {
    match request.wire_api {
        WireApi::Chat => complete_chat(request, cancellation, on_delta, on_thought).await,
        WireApi::Responses => {
            crate::responses::complete_responses(request, cancellation, on_delta, on_thought).await
        }
    }
}

async fn complete_chat(
    request: &NativeCompletionRequest,
    cancellation: &Cancellation,
    on_delta: Option<NativeTextDelta>,
    on_thought: Option<NativeTextDelta>,
) -> NativeResult<NativeCompletion> {
    cancellation.check()?;
    let body = build_chat_body(request)?;
    let endpoint = format!(
        "{}/chat/completions",
        normalize_upstream_base_url(&request.base_url)?.trim_end_matches('/')
    );
    let client = upstream_http_client()?;
    let stream_idle_timeout = effective_stream_idle_timeout(request.options.stream_idle_timeout);
    let send = client
        .post(endpoint)
        .bearer_auth(&request.api_key)
        .header("Content-Type", "application/json")
        .json(&body)
        .send();
    let response = await_with_stream_idle_timeout(
        send,
        stream_idle_timeout,
        cancellation,
        "Native upstream request stream timed out",
        |error| transport_error(error, cancellation),
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        if status.is_redirection() {
            return Err(NativeError::provider(
                NativeProviderErrorKind::Transient,
                "Native upstream redirect was not followed [redacted]",
            ));
        }
        return Err(read_http_error(response, status.as_u16(), request, cancellation).await);
    }
    if request.streaming {
        parse_chat_stream(
            response,
            cancellation,
            stream_idle_timeout,
            on_delta,
            on_thought,
        )
        .await
    } else {
        let payload = await_with_stream_idle_timeout(
            response.json::<Value>(),
            stream_idle_timeout,
            cancellation,
            "Native upstream response stream timed out",
            |error| NativeError::malformed(error.to_string()),
        )
        .await?;
        let completion = parse_chat_response(&payload)?;
        if let (Some(callback), Some(reasoning)) =
            (on_thought.as_ref(), completion.reasoning.as_deref())
        {
            if !reasoning.is_empty() {
                callback(reasoning);
            }
        }
        Ok(completion)
    }
}

fn build_chat_body(request: &NativeCompletionRequest) -> NativeResult<Value> {
    let mut messages = Vec::with_capacity(request.messages.len());
    let mut image_bytes = 0usize;
    for message in &request.messages {
        let mut value = serde_json::to_value(message)
            .map_err(|error| NativeError::malformed(error.to_string()))?;
        if let Some(object) = value.as_object_mut() {
            object.remove("nativeResponses");
            object.remove("nativeToolOutcome");
            if let Some(parts) = object.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    let bytes = part
                        .get("image_url")
                        .and_then(Value::as_object)
                        .and_then(|image| image.get("url"))
                        .and_then(Value::as_str)
                        .map(data_url_bytes)
                        .unwrap_or(0);
                    image_bytes = image_bytes.saturating_add(bytes);
                    if image_bytes > MAX_IMAGE_BYTES {
                        return Err(NativeError::Image(
                            "the request images exceed 50 MiB; use fewer or smaller images in a new conversation."
                                .to_string(),
                        ));
                    }
                }
            }
        }
        messages.push(value);
    }
    let options = &request.options;
    let mut body = Map::new();
    body.insert("model".to_string(), json!(request.model));
    body.insert("messages".to_string(), Value::Array(messages));
    if request.tools.is_empty() {
        body.insert("tool_choice".to_string(), json!("none"));
    } else {
        body.insert(
            "tools".to_string(),
            serde_json::to_value(&request.tools)
                .map_err(|error| NativeError::malformed(error.to_string()))?,
        );
        body.insert("tool_choice".to_string(), json!("auto"));
        if let Some(parallel) = options.parallel_tool_calls {
            body.insert("parallel_tool_calls".to_string(), json!(parallel));
        }
    }
    body.insert("stream".to_string(), json!(request.streaming));
    if request.streaming && options.include_usage {
        body.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
    }
    insert_common_options(&mut body, options);
    if let Some(schema) = request.output_schema.as_ref() {
        let response_format = match schema.get("type").and_then(Value::as_str) {
            Some("json_schema" | "json_object") => schema.clone(),
            _ => json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "ads_output",
                    "strict": true,
                    "schema": schema,
                }
            }),
        };
        body.insert("response_format".to_string(), response_format);
    }
    Ok(Value::Object(body))
}

fn insert_common_options(body: &mut Map<String, Value>, options: &crate::NativeRequestOptions) {
    if let Some(value) = options.temperature {
        body.insert("temperature".to_string(), json!(value));
    }
    if let Some(value) = options.top_p {
        body.insert("top_p".to_string(), json!(value));
    }
    if let Some(value) = options.max_tokens {
        body.insert("max_tokens".to_string(), json!(value));
    }
    if let Some(value) = options.reasoning_effort.as_deref() {
        body.insert("reasoning_effort".to_string(), json!(value));
    }
}

fn data_url_bytes(url: &str) -> usize {
    let Some((_, data)) = url.split_once(',') else {
        return 0;
    };
    data.len().saturating_mul(3) / 4
}

fn parse_chat_response(payload: &Value) -> NativeResult<NativeCompletion> {
    let root = payload
        .as_object()
        .ok_or_else(|| NativeError::malformed("expected a JSON object"))?;
    let choice = root
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(Value::as_object)
        .ok_or_else(|| NativeError::malformed("missing choices[0]"))?;
    let message = choice
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| NativeError::malformed("missing choices[0].message"))?;
    let text = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let reasoning = extract_reasoning_str(message)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let tool_calls = parse_tool_calls(message.get("tool_calls"))?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    validate_finish_reason(finish_reason.as_deref(), &tool_calls)?;
    Ok(NativeCompletion {
        text,
        reasoning,
        tool_calls,
        finish_reason,
        usage: parse_usage(root.get("usage")),
        native_responses: None,
    })
}

async fn parse_chat_stream(
    mut response: reqwest::Response,
    cancellation: &Cancellation,
    stream_idle_timeout: Option<Duration>,
    on_delta: Option<NativeTextDelta>,
    on_thought: Option<NativeTextDelta>,
) -> NativeResult<NativeCompletion> {
    let mut buffer = Vec::new();
    let mut text = String::new();
    let mut reasoning_text = String::new();
    let mut usage = None;
    let mut finish_reason = None;
    let mut content_chunks = Vec::new();
    let mut streamed = false;
    let mut calls = BTreeMap::<usize, NativeToolCall>::new();
    let mut saw_choice = false;
    let mut saw_done = false;

    loop {
        cancellation.check()?;
        let chunk = await_with_stream_idle_timeout(
            response.chunk(),
            stream_idle_timeout,
            cancellation,
            "Native upstream stream timed out",
            |error| {
                if cancellation.is_cancelled() {
                    NativeError::Cancelled
                } else {
                    NativeError::provider(
                        NativeProviderErrorKind::Transient,
                        format!("Native upstream stream disconnected: {error}"),
                    )
                }
            },
        )
        .await?;
        let eof = chunk.is_none();
        if let Some(chunk) = chunk {
            buffer.extend_from_slice(&chunk);
        } else if !buffer.is_empty() {
            buffer.extend_from_slice(b"\n\n");
        }
        while let Some((event, rest)) = take_sse_event_bytes(&buffer)? {
            buffer = rest;
            if event.is_empty() {
                continue;
            }
            let data = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                saw_done = true;
                break;
            }
            let payload: Value = serde_json::from_str(data)
                .map_err(|error| NativeError::malformed(format!("invalid SSE JSON: {error}")))?;
            let root = payload
                .as_object()
                .ok_or_else(|| NativeError::malformed("SSE payload is not an object"))?;
            if let Some(parsed) = parse_usage(root.get("usage")) {
                usage = Some(parsed);
            }
            let choices = match root.get("choices") {
                None => &[][..],
                Some(Value::Array(values)) => values,
                Some(_) => return Err(NativeError::malformed("SSE choices is not an array")),
            };
            let Some(choice) = choices.first() else {
                continue;
            };
            let choice = choice
                .as_object()
                .ok_or_else(|| NativeError::malformed("SSE choice is not an object"))?;
            saw_choice = true;
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if !SUPPORTED_FINISH_REASONS.contains(&reason) {
                    return Err(NativeError::malformed("unsupported finish_reason"));
                }
                if finish_reason
                    .as_deref()
                    .is_some_and(|value| value != reason)
                {
                    return Err(NativeError::malformed("conflicting finish reasons"));
                }
                finish_reason = Some(reason.to_string());
            }
            let delta = match choice.get("delta") {
                None => None,
                Some(Value::Object(value)) => Some(value),
                Some(_) => return Err(NativeError::malformed("SSE delta is not an object")),
            };
            if let Some(delta) = delta {
                if delta
                    .get("function_call")
                    .is_some_and(|value| !value.is_null())
                {
                    return Err(NativeError::malformed(
                        "legacy function_call deltas are unsupported",
                    ));
                }
                if let Some(reasoning_delta) = extract_reasoning_str(delta) {
                    reasoning_text.push_str(reasoning_delta);
                    if let Some(callback) = on_thought.as_ref() {
                        callback(&reasoning_text);
                    }
                }
                if let Some(content) = delta.get("content") {
                    if !content.is_null() {
                        let content = content
                            .as_str()
                            .ok_or_else(|| NativeError::malformed("SSE content is not a string"))?;
                        text.push_str(content);
                        content_chunks.push(content.to_string());
                    }
                }
                if let Some(tool_calls) = delta.get("tool_calls") {
                    if !tool_calls.is_null() {
                        let tool_calls = tool_calls.as_array().ok_or_else(|| {
                            NativeError::malformed("SSE tool_calls is not an array")
                        })?;
                        for value in tool_calls {
                            merge_tool_call(&mut calls, value)?;
                        }
                    }
                }
            }
            if finish_reason
                .as_deref()
                .is_some_and(|reason| reason != "tool_calls")
                && !streamed
            {
                // Chat lacks per-message phases, so finish_reason is the first
                // point where a tool-call round is ruled out.
                emit_chat_snapshots(&content_chunks, on_delta.as_ref());
                streamed = true;
            }
        }
        if eof || saw_done {
            break;
        }
    }
    if !saw_done {
        return Err(NativeError::provider(
            NativeProviderErrorKind::Transient,
            "Native upstream stream ended before a complete response",
        ));
    }
    if !saw_choice {
        return Err(NativeError::malformed(
            "stream ended before a complete response",
        ));
    }
    let tool_calls = complete_tool_calls(calls)?;
    validate_finish_reason(finish_reason.as_deref(), &tool_calls)?;
    if !streamed && tool_calls.is_empty() {
        emit_chat_snapshots(&content_chunks, on_delta.as_ref());
    }
    Ok(NativeCompletion {
        text,
        reasoning: (!reasoning_text.trim().is_empty()).then_some(reasoning_text),
        tool_calls,
        finish_reason,
        usage,
        native_responses: None,
    })
}

fn emit_chat_snapshots(chunks: &[String], callback: Option<&NativeTextDelta>) {
    let Some(callback) = callback else {
        return;
    };
    let mut text = String::new();
    for chunk in chunks {
        text.push_str(chunk);
        if !text.is_empty() {
            callback(&text);
        }
    }
}

pub(crate) fn take_sse_event_bytes(buffer: &[u8]) -> NativeResult<Option<(String, Vec<u8>)>> {
    let separator = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| (index, 4))
        .or_else(|| {
            buffer
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|index| (index, 2))
        });
    let Some((index, length)) = separator else {
        return Ok(None);
    };
    let event = std::str::from_utf8(&buffer[..index])
        .map_err(|_| NativeError::malformed("returned malformed SSE encoding"))?
        .to_string();
    Ok(Some((event, buffer[index + length..].to_vec())))
}

fn merge_tool_call(calls: &mut BTreeMap<usize, NativeToolCall>, value: &Value) -> NativeResult<()> {
    let record = value
        .as_object()
        .ok_or_else(|| NativeError::malformed("tool-call chunk is not an object"))?;
    let index = record
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| NativeError::malformed("tool-call chunk has no valid index"))?;
    let call = calls
        .entry(index)
        .or_insert_with(|| NativeToolCall::new("", "", ""));
    if let Some(id) = record.get("id").and_then(Value::as_str) {
        if !id.trim().is_empty() {
            if !call.id.is_empty() && call.id != id {
                return Err(NativeError::malformed(
                    "tool-call id changed between chunks",
                ));
            }
            call.id = id.to_string();
        }
    }
    let function = record
        .get("function")
        .and_then(Value::as_object)
        .ok_or_else(|| NativeError::malformed("tool-call chunk has no function"))?;
    if let Some(name) = function.get("name").and_then(Value::as_str) {
        if !name.is_empty() {
            if !call.function.name.is_empty() && call.function.name != name {
                return Err(NativeError::malformed(
                    "tool-call name changed between chunks",
                ));
            }
            call.function.name = name.to_string();
        }
    }
    if let Some(arguments) = function.get("arguments") {
        if !arguments.is_null() {
            let arguments = arguments
                .as_str()
                .ok_or_else(|| NativeError::malformed("tool-call arguments are not a string"))?;
            call.function.arguments.push_str(arguments);
        }
    }
    Ok(())
}

fn complete_tool_calls(
    calls: BTreeMap<usize, NativeToolCall>,
) -> NativeResult<Vec<NativeToolCall>> {
    for (position, (index, _)) in calls.iter().enumerate() {
        if position != *index {
            return Err(NativeError::malformed("non-contiguous tool-call indexes"));
        }
    }
    let mut ids = std::collections::HashSet::new();
    let mut result = Vec::with_capacity(calls.len());
    for (_, call) in calls {
        if call.id.is_empty()
            || call.function.name.is_empty()
            || call.function.arguments.trim().is_empty()
        {
            return Err(NativeError::malformed("incomplete tool call"));
        }
        if !ids.insert(call.id.clone()) {
            return Err(NativeError::malformed("duplicate tool-call id"));
        }
        result.push(call);
    }
    Ok(result)
}

fn extract_reasoning_str(map: &serde_json::Map<String, Value>) -> Option<&str> {
    map.get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            map.get("reasoning")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
}

fn parse_tool_calls(value: Option<&Value>) -> NativeResult<Vec<NativeToolCall>> {
    let values = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(values)) => values,
        Some(_) => return Err(NativeError::malformed("tool_calls is not an array")),
    };
    let mut result = Vec::with_capacity(values.len());
    let mut ids = std::collections::HashSet::new();
    for value in values {
        let record = value
            .as_object()
            .ok_or_else(|| NativeError::malformed("tool call is not an object"))?;
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| NativeError::malformed("tool call has no id"))?;
        let function = record
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| NativeError::malformed("tool call has no function"))?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| NativeError::malformed("tool call has no name"))?;
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| NativeError::malformed("tool call has no arguments"))?;
        if !ids.insert(id.to_string()) {
            return Err(NativeError::malformed("duplicate tool-call id"));
        }
        result.push(NativeToolCall::new(id, name, arguments));
    }
    Ok(result)
}

fn validate_finish_reason(
    finish_reason: Option<&str>,
    tool_calls: &[NativeToolCall],
) -> NativeResult<()> {
    if finish_reason.is_some_and(|reason| !SUPPORTED_FINISH_REASONS.contains(&reason)) {
        return Err(NativeError::malformed("unsupported finish_reason"));
    }
    if finish_reason == Some("tool_calls") && tool_calls.is_empty() {
        return Err(NativeError::malformed(
            "tool_calls finish reason without tool calls",
        ));
    }
    if finish_reason != Some("tool_calls") && !tool_calls.is_empty() {
        return Err(NativeError::malformed(
            "tool calls without a tool_calls finish reason",
        ));
    }
    Ok(())
}

pub(crate) fn parse_usage(value: Option<&Value>) -> Option<NativeUsage> {
    let record = value?.as_object()?;
    let read = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| record.get(*key).and_then(Value::as_u64).filter(|_| true))
    };
    let usage = NativeUsage {
        input_tokens: read(&["prompt_tokens", "input_tokens"]),
        output_tokens: read(&["completion_tokens", "output_tokens"]),
        total_tokens: read(&["total_tokens"]),
        context_used: None,
        context_size: None,
    };
    (!usage.is_empty()).then_some(usage)
}

pub(crate) async fn read_http_error(
    mut response: reqwest::Response,
    status: u16,
    request: &NativeCompletionRequest,
    cancellation: &Cancellation,
) -> NativeError {
    let mut bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + HTTP_ERROR_BODY_TIMEOUT;
    while bytes.len() < MAX_HTTP_ERROR_BODY_BYTES {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let next = tokio::select! {
            _ = cancellation.cancelled() => return NativeError::Cancelled,
            chunk = tokio::time::timeout(remaining, response.chunk()) => chunk,
        };
        match next {
            Ok(Ok(Some(chunk))) => {
                let take = (MAX_HTTP_ERROR_BODY_BYTES - bytes.len()).min(chunk.len());
                bytes.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            _ => break,
        }
    }
    let detail = extract_sanitized_http_error_detail(&bytes, &request.api_key);
    eprintln!(
        "[ads-native] upstream HTTP error status={status} wire_api={:?} model={} detail={}",
        request.wire_api,
        request.model,
        detail.as_deref().unwrap_or("<empty body>")
    );
    NativeError::ProviderHttp { status, detail }
}

pub(crate) fn extract_sanitized_http_error_detail(bytes: &[u8], api_key: &str) -> Option<String> {
    let raw = String::from_utf8_lossy(bytes);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let extracted = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|value| extract_json_error_detail(&value))
        .unwrap_or_else(|| trimmed.to_string());
    let sanitized = redact_http_error_detail(&extracted, api_key);
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, MAX_HTTP_ERROR_DETAIL_CHARS))
}

fn extract_json_error_detail(value: &Value) -> Option<String> {
    let root = value.as_object()?;
    let read_non_empty = |obj: &Map<String, Value>, keys: &[&str]| {
        keys.iter().find_map(|key| {
            obj.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    };
    if let Some(err) = root.get("error") {
        if let Some(text) = err.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(text.to_string());
        }
        if let Some(err_obj) = err.as_object() {
            let message = read_non_empty(err_obj, &["message", "detail", "reason"]);
            let code = read_non_empty(err_obj, &["code", "type"]);
            return match (code, message) {
                (Some(code), Some(message)) => {
                    if message
                        .to_ascii_lowercase()
                        .contains(&code.to_ascii_lowercase())
                    {
                        Some(message)
                    } else {
                        Some(format!("[{code}] {message}"))
                    }
                }
                (None, Some(message)) => Some(message),
                (Some(code), None) => Some(code),
                (None, None) => None,
            };
        }
    }
    read_non_empty(root, &["message", "detail", "error_description"])
}

fn redact_http_error_detail(input: &str, api_key: &str) -> String {
    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let trimmed_key = api_key.trim();
    let mut text = if trimmed_key.len() < 4 {
        input.to_string()
    } else {
        input.replace(trimmed_key, "[redacted]")
    };
    let bearer_re = BEARER_RE.get_or_init(|| {
        Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("bearer regex")
    });
    text = bearer_re
        .replace_all(&text, "Bearer [redacted]")
        .into_owned();
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(
            r"\b(?:sk-[A-Za-z0-9_-]{12,}|AIza[0-9A-Za-z_-]{20,}|gh[pousr]_[A-Za-z0-9_]{16,}|xox[baprs]-[A-Za-z0-9-]{12,}|AKIA[0-9A-Z]{16})\b",
        )
        .expect("token regex")
    });
    token_re.replace_all(&text, "[redacted]").into_owned()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn transport_error(error: reqwest::Error, cancellation: &Cancellation) -> NativeError {
    if cancellation.is_cancelled() {
        return NativeError::Cancelled;
    }
    NativeError::provider(
        NativeProviderErrorKind::Transient,
        format!("Native upstream transport failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_chat_tool_call_completion() {
        let call = NativeToolCall::new("call-1", "read_file", "{\"path\":\"a\"}");
        assert!(validate_finish_reason(Some("tool_calls"), &[call]).is_ok());
        assert!(
            validate_finish_reason(Some("stop"), &[NativeToolCall::new("a", "b", "{}")]).is_err()
        );
        assert!(validate_finish_reason(Some("tool_calls"), &[]).is_err());
    }

    #[test]
    fn parses_usage_aliases() {
        let usage = parse_usage(Some(&json!({
            "prompt_tokens": 3,
            "completion_tokens": 4,
            "total_tokens": 7
        })))
        .expect("usage");
        assert_eq!(usage.input_tokens, Some(3));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.total_tokens, Some(7));
    }

    #[test]
    fn extract_reasoning_str_falls_back_when_reasoning_content_is_null_or_empty() {
        let null_case = json!({
            "reasoning_content": null,
            "reasoning": "Thinking step 1"
        });
        assert_eq!(
            extract_reasoning_str(null_case.as_object().unwrap()),
            Some("Thinking step 1")
        );

        let empty_case = json!({
            "reasoning_content": "",
            "reasoning": "Thinking step 2"
        });
        assert_eq!(
            extract_reasoning_str(empty_case.as_object().unwrap()),
            Some("Thinking step 2")
        );

        let preferred_case = json!({
            "reasoning_content": "Primary thought",
            "reasoning": "Fallback thought"
        });
        assert_eq!(
            extract_reasoning_str(preferred_case.as_object().unwrap()),
            Some("Primary thought")
        );
    }

    #[test]
    fn extracts_and_redacts_upstream_http_error_details() {
        let synthetic_api_key = ["test", "-secret-", "key-1234567890"].concat();
        let synthetic_sk = ["sk-", "live1234567890abcdef"].concat();
        let body = json!({
            "error": {
                "code": "model_not_found",
                "message": format!(
                    "Model agy:gemini-4-neon not found for Bearer {} using {} and {}",
                    "tok_abcdef1234567890", synthetic_api_key, synthetic_sk
                )
            }
        })
        .to_string();
        let detail = extract_sanitized_http_error_detail(body.as_bytes(), &synthetic_api_key)
            .expect("detail");
        assert!(detail.starts_with("[model_not_found] "), "got {detail}");
        assert!(detail.contains("agy:gemini-4-neon"), "got {detail}");
        assert!(
            !detail.contains(&synthetic_api_key),
            "leaked api_key: {detail}"
        );
        assert!(!detail.contains(&synthetic_sk), "leaked sk token: {detail}");
        assert!(
            !detail.contains("tok_abcdef1234567890"),
            "leaked bearer: {detail}"
        );

        let formatted = NativeError::ProviderHttp {
            status: 400,
            detail: Some(detail),
        }
        .to_string();
        assert!(formatted.starts_with("Native upstream request failed with status 400: "));
        assert_eq!(
            NativeError::ProviderHttp {
                status: 400,
                detail: None
            }
            .to_string(),
            "Native upstream request failed with status 400"
        );
    }
}
