use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ads_contract::models::{ModelConfig, ModelProvider};
use ads_contract::native_transcript::NativeTranscriptTurnStatus;
use ads_native::{
    AdsMiddleware, CfMemClient, CfMemMiddleware, MiddlewareFuture, MiddlewarePipeline,
    ModelResolver, NativePromptRunner, NativePromptRunnerOptions, TurnContext,
};
use ads_runtime::{
    LaneTurn, LaneTurnKey, LaneTurnKind, PromptQueueRunOutcome, PromptQueueRunner, PromptRunContext,
};
use ads_state::{
    BeginNativeTurn, CONVERSATION_SERVICE, EnqueuePromptInput, HistoryStore, NativeTranscriptStore,
    PromptQueueLane, PromptQueueStore, StateDb, UpstreamCredentialStore, UpstreamCredentials,
    save_model_service, upsert_model_config, upsert_model_provider, workspace_state_path_in,
};
use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const OWNER: &str = "user-1";
const HISTORY_KEY: &str = "user-1::session-1::main";
const LOGICAL_HISTORY_KEY: &str = "user-1::session-1::main";
const NAMESPACE: &str = "web-acopilot";
const CHAT_SESSION_ID: &str = "main";
const SESSION_ID: &str = "session-1";
const PEPPER: &str = "native-runner-test-pepper";

struct Harness {
    db: StateDb,
    runner: Arc<NativePromptRunner>,
    events: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    workspace: PathBuf,
    base_url: String,
    upstream: JoinHandle<()>,
}

impl Harness {
    async fn start(router: Router) -> Self {
        Self::start_with_wire(router, "chat", Arc::new(Mutex::new(Vec::new()))).await
    }

    async fn start_with_wire(
        router: Router,
        wire_api: &str,
        requests: Arc<Mutex<Vec<Value>>>,
    ) -> Self {
        Self::start_inner(router, wire_api, requests, None, None).await
    }

    async fn start_with_retry(
        router: Router,
        requests: Arc<Mutex<Vec<Value>>>,
        retry_count: usize,
        backoff_ms: Vec<u64>,
    ) -> Self {
        Self::start_inner(
            router,
            "chat",
            requests,
            None,
            Some((retry_count, Some(backoff_ms))),
        )
        .await
    }

    async fn start_with_middleware(
        router: Router,
        requests: Arc<Mutex<Vec<Value>>>,
        middleware: MiddlewarePipeline,
    ) -> Self {
        Self::start_inner(router, "chat", requests, Some(middleware), None).await
    }

    async fn start_inner(
        router: Router,
        wire_api: &str,
        requests: Arc<Mutex<Vec<Value>>>,
        middleware: Option<MiddlewarePipeline>,
        retry: Option<(usize, Option<Vec<u64>>)>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let base_url = format!("http://{address}/v1");
        let upstream = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let directory = tempdir().expect("temp dir");
        let workspace = directory.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let db = StateDb::open(directory.path().join("state.db")).expect("state db");
        configure_model(&db, &base_url, wire_api);

        let credentials = UpstreamCredentialStore::with_pepper(PEPPER);
        let resolver = ModelResolver::new(db.clone()).with_credential_store(credentials);
        let mut options = NativePromptRunnerOptions::new(db.clone(), resolver);
        options.turn_timeout = None;
        options.middleware = middleware;
        if let Some((retry_count, backoff_ms)) = retry {
            options.upstream_retry_count = retry_count;
            options.retry_backoff_ms = backoff_ms;
        }
        let runner = Arc::new(NativePromptRunner::new(options));
        let events = Arc::new(Mutex::new(Vec::new()));
        // Keep the temp directory alive for the lifetime of the database.
        std::mem::forget(directory);
        Self {
            db,
            runner,
            events,
            requests,
            workspace,
            base_url,
            upstream,
        }
    }

    fn context(&self) -> PromptRunContext {
        let events = Arc::clone(&self.events);
        PromptRunContext::new(Arc::new(move |payload| {
            events.lock().expect("events").push(payload);
        }))
    }

    fn enqueue(&self, client_message_id: &str, text: &str) -> ads_state::PromptQueueEntry {
        self.enqueue_payload(client_message_id, payload(text))
    }

    fn enqueue_payload(
        &self,
        client_message_id: &str,
        payload: Map<String, Value>,
    ) -> ads_state::PromptQueueEntry {
        let connection = self.db.connect().expect("connection");
        let store = PromptQueueStore::new(&connection).expect("prompt queue store");
        let now = now_ms();
        store
            .enqueue(
                EnqueuePromptInput {
                    client_message_id: client_message_id.to_string(),
                    lane: lane(),
                    user_id: 42,
                    workspace_root: self.workspace.to_string_lossy().to_string(),
                    payload,
                    retry_failed: false,
                    retry_original: false,
                    created_at: Some(now),
                    not_before_ms: None,
                },
                now,
            )
            .expect("enqueue")
            .entry
    }

    fn request_bodies(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }

    fn event_types(&self) -> Vec<String> {
        self.events
            .lock()
            .expect("events")
            .iter()
            .filter_map(|event| event.get("type").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    fn all_events(&self) -> Vec<Value> {
        self.events.lock().expect("events").clone()
    }

    fn events_of(&self, kind: &str) -> Vec<Value> {
        self.events
            .lock()
            .expect("events")
            .iter()
            .filter(|event| event.get("type").and_then(Value::as_str) == Some(kind))
            .cloned()
            .collect()
    }

    fn history(&self) -> Vec<ads_contract::ws::HistoryEntry> {
        let connection = self.db.connect().expect("connection");
        HistoryStore::new(NAMESPACE, 1000, 100_000)
            .get(&connection, HISTORY_KEY)
            .expect("history")
    }

    fn transcript_status(&self) -> NativeTranscriptTurnStatus {
        let connection = self.db.connect().expect("connection");
        let transcript_id: String = connection
            .query_row(
                "SELECT transcript_id FROM native_transcript_turns ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("transcript id");
        let store = NativeTranscriptStore::new(&connection, &[]);
        let turns = store
            .list_turns(&transcript_id, None, false)
            .expect("transcript turns");
        turns.last().expect("a transcript turn").status
    }

    fn transcript_messages(&self) -> Vec<Value> {
        let connection = self.db.connect().expect("connection");
        let messages_json: String = connection
            .query_row(
                "SELECT messages_json FROM native_transcript_turns ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("transcript messages");
        serde_json::from_str(&messages_json).expect("transcript messages json")
    }

    fn transcript_projection_messages(&self) -> Vec<Value> {
        let connection = self.db.connect().expect("connection");
        let transcript_id: String = connection
            .query_row(
                "SELECT transcript_id FROM native_transcript_turns ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("transcript id");
        let store = NativeTranscriptStore::new(&connection, &[]);
        let turns = store
            .list_turns(&transcript_id, None, true)
            .expect("transcript turns");
        turns
            .last()
            .expect("a transcript turn")
            .messages
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn transcript_entries(&self) -> Vec<Value> {
        let connection = self.db.connect().expect("connection");
        let entries_json: String = connection
            .query_row(
                "SELECT entries_json FROM native_transcript_turns ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("transcript entries");
        serde_json::from_str(&entries_json).expect("transcript entries json")
    }

    fn set_model_config_json(&self, config: Value) {
        let connection = self.db.connect().expect("connection");
        connection
            .execute(
                "UPDATE model_configs SET config_json = ?1 WHERE id = 'model-1'",
                [config.to_string()],
            )
            .expect("update model config");
    }

    async fn drain(&self) {
        self.upstream.abort();
    }
}

fn configure_model(db: &StateDb, base_url: &str, wire_api: &str) {
    let now = now_ms();
    let mut connection = db.connect().expect("connection");
    upsert_model_provider(
        &connection,
        &ModelProvider {
            id: "prov-1".to_string(),
            name: "Test".to_string(),
            base_url: base_url.to_string(),
            credential_profile: Some("prov-1".to_string()),
            wire_api: Some(wire_api.to_string()),
            is_enabled: true,
            updated_at: None,
        },
        now,
    )
    .expect("provider");
    UpstreamCredentialStore::with_pepper(PEPPER)
        .save(
            &connection,
            OWNER,
            &UpstreamCredentials {
                base_url: base_url.to_string(),
                provider: "test".to_string(),
                api_key: "test-key".to_string(),
            },
            Some("prov-1"),
        )
        .expect("credentials");
    upsert_model_config(
        &mut connection,
        &ModelConfig {
            id: "model-1".to_string(),
            model_id: "fake-model".to_string(),
            display_name: "Fake".to_string(),
            provider: "test".to_string(),
            provider_id: Some("prov-1".to_string()),
            is_enabled: true,
            is_default: true,
            config_json: Some(json!({ "max_output_tokens": 1024 })),
            updated_at: None,
        },
        now,
    )
    .expect("model config");
    save_model_service(
        &mut connection,
        CONVERSATION_SERVICE,
        &["model-1".to_string()],
        Some("model-1"),
    )
    .expect("model service");
}

fn lane() -> PromptQueueLane {
    PromptQueueLane {
        auth_user_id: OWNER.to_string(),
        session_id: SESSION_ID.to_string(),
        chat_session_id: CHAT_SESSION_ID.to_string(),
        history_key: HISTORY_KEY.to_string(),
        logical_history_key: LOGICAL_HISTORY_KEY.to_string(),
        lane_namespace: NAMESPACE.to_string(),
        lane_generation: 1,
    }
}

fn payload(text: &str) -> Map<String, Value> {
    json!({ "text": text, "images": [] })
        .as_object()
        .expect("payload object")
        .clone()
}

fn transcript_id_for(entry: &ads_state::PromptQueueEntry) -> String {
    let value = json!({
        "version": 2,
        "owner": entry.auth_user_id,
        "sessionKey": entry.user_id.to_string(),
        "projectId": ads_state::derive_project_session_id(&entry.workspace_root),
        "domain": "default",
        "lane": "acopilot",
        "lifecycle": "durable",
    });
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as i64
}

fn chat_stream_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
                "data: [DONE]\n\n"
            );
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                body.to_string(),
            )
                .into_response()
        }),
    )
}

fn chat_directive_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let content = "Before directive\n<<<tool.memory.update op=\"add\">>>\nremember directive\n>>>\nAfter directive";
            let event = json!({
                "choices": [{"delta": {"content": content}, "finish_reason": "stop"}]
            });
            let body = format!("data: {event}\n\ndata: [DONE]\n\n");
            ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
        }),
    )
}

fn chat_stream_router_captured(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                requests.lock().expect("requests").push(payload);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], body.to_string()).into_response()
            }
        }),
    )
}

fn chat_error_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response() }),
    )
}

fn chat_retry_once_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let attempt = {
                    let mut requests = requests.lock().expect("requests");
                    requests.push(payload);
                    requests.len()
                };
                if attempt == 1 {
                    return (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "temporary upstream failure",
                    )
                        .into_response();
                }
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], body.to_string()).into_response()
            }
        }),
    )
}

fn chat_compaction_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let is_summary = payload.get("tools").is_none();
                let round = {
                    let mut requests = requests.lock().expect("requests");
                    requests.push(payload);
                    requests.len()
                };
                if is_summary {
                    let body = json!({
                        "choices": [{
                            "message": {"role": "assistant", "content": "Read the first evidence batch."},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 8, "total_tokens": 58}
                    })
                    .to_string();
                    return ([(header::CONTENT_TYPE, "application/json")], body).into_response();
                }
                let responses = if round <= 3 {
                    vec![
                        json!({"choices": [{"delta": {"tool_calls": [
                            {"index": 0, "type": "function", "id": format!("read-{round}"), "function": {"name": "read_file", "arguments": json!({"file": "large.txt"}).to_string()}}
                        ]}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ]
                } else {
                    vec![
                        json!({"choices": [{"delta": {"content": "done after compaction"}, "finish_reason": "stop"}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 3, "total_tokens": 23}}),
                    ]
                };
                let body = responses
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_hanging_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            (axum::http::StatusCode::OK, "late").into_response()
        }),
    )
}

fn chat_tool_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                requests.lock().expect("requests").push(payload);
                let round = requests.lock().expect("requests").len();
                let patch = [
                    "*** Begin Patch",
                    "*** Add File: created.txt",
                    "+created by the tool loop",
                    "*** End Patch",
                ]
                .join("\n");
                let responses = if round == 1 {
                    vec![
                        json!({"choices": [{"delta": {"tool_calls": [
                            {"index": 0, "type": "function", "id": "read-1", "function": {"name": "read_file", "arguments": json!({"file": "notes.txt"}).to_string()}},
                            {"index": 1, "type": "function", "id": "patch-1", "function": {"name": "apply_patch", "arguments": json!({"patch": patch}).to_string()}}
                        ]}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}}),
                    ]
                } else {
                    vec![
                        json!({"choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 1, "total_tokens": 21}}),
                    ]
                };
                let body = responses
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_pending_command_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                requests.lock().expect("requests").push(payload);
                let round = requests.lock().expect("requests").len();
                let response = match round {
                    1 => json!({"choices": [{"delta": {
                        "content": "I need to inspect the process before waiting.",
                        "tool_calls": [{
                            "index": 0,
                            "type": "function",
                            "id": "exec-1",
                            "function": {
                                "name": "exec_command",
                                "arguments": json!({
                                    "cmd": "/bin/sh",
                                    "args": ["-c", "sleep 1; printf 'finished\\n'"],
                                    "yield_time_ms": 1
                                }).to_string()
                            }
                        }]
                    }, "finish_reason": null}]}),
                    2 => json!({"choices": [{"delta": {"content": "too early"}, "finish_reason": "stop"}]}),
                    _ => json!({"choices": [{"delta": {"content": "command complete"}, "finish_reason": "stop"}]}),
                };
                let mut body = format!("data: {response}\n\n");
                if round == 1 {
                    body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
                }
                body.push_str("data: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_natural_language_command_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let round = {
                    let mut requests = requests.lock().expect("requests");
                    requests.push(payload);
                    requests.len()
                };
                let response = if round == 1 {
                    json!({"choices": [{"delta": {
                        "content": "I should inspect the logs before acting.",
                        "tool_calls": [{
                            "index": 0,
                            "type": "function",
                            "id": "invalid-command",
                            "function": {
                                "name": "exec_command",
                                "arguments": json!({
                                    "cmd": "I should inspect the logs before acting."
                                }).to_string()
                            }
                        }]
                    }, "finish_reason": null}]})
                } else {
                    json!({"choices": [{"delta": {"content": "invalid command rejected"}, "finish_reason": "stop"}]})
                };
                let mut body = format!("data: {response}\n\n");
                if round == 1 {
                    body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
                }
                body.push_str("data: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_relative_command_router(requests: Arc<Mutex<Vec<Value>>>, arguments: Value) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            let arguments = arguments.clone();
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let round = {
                    let mut requests = requests.lock().expect("requests");
                    requests.push(payload);
                    requests.len()
                };
                let response = if round == 1 {
                    json!({"choices": [{"delta": {"tool_calls": [{
                        "index": 0,
                        "type": "function",
                        "id": "relative-command",
                        "function": {
                            "name": "exec_command",
                                "arguments": arguments.to_string()
                        }
                    }]}, "finish_reason": null}]})
                } else {
                    json!({"choices": [{"delta": {"content": "relative command complete"}, "finish_reason": "stop"}]})
                };
                let mut body = format!("data: {response}\n\n");
                if round == 1 {
                    body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
                }
                body.push_str("data: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_parallel_tool_router_captured(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                requests.lock().expect("requests").push(payload);
                let responses = [
                    json!({"choices": [{"delta": {"tool_calls": [
                        {"index": 0, "type": "function", "id": "first-1", "function": {"name": "read_file", "arguments": "{\"file\":\"notes.txt\"}"}},
                        {"index": 1, "type": "function", "id": "second-1", "function": {"name": "read_file", "arguments": "{\"file\":\"notes.txt\"}"}}
                    ]}, "finish_reason": null}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}}),
                ];
                let body = responses
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn chat_subagent_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                assert_eq!(
                    payload.get("stream").and_then(Value::as_bool),
                    Some(true),
                    "both parent and child Native turns should stream"
                );
                let round = {
                    let mut guard = requests.lock().expect("requests");
                    guard.push(payload);
                    guard.len()
                };
                let responses = match round {
                    1 => vec![
                        json!({"choices": [{"delta": {"tool_calls": [{
                            "index": 0,
                            "type": "function",
                            "id": "subagent-call-1",
                            "function": {
                                "name": "invoke_subagent",
                                "arguments": json!({
                                    "prompt": "Read hello.txt and report its contents.",
                                    "role": "research",
                                    "title": "Inspect hello.txt",
                                    "read_only": true
                                }).to_string()
                            }
                        }]}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ],
                    2 => vec![
                        json!({"choices": [{"delta": {"reasoning_content": "I should read hello.txt first."}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {"tool_calls": [{
                            "index": 0,
                            "type": "function",
                            "id": "child-read-1",
                            "function": {
                                "name": "read_file",
                                "arguments": json!({"file": "hello.txt"}).to_string()
                            }
                        }]}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ],
                    3 => vec![
                        json!({"choices": [{"delta": {"content": "hello.txt contains: "}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {"content": "subagent verified"}, "finish_reason": "stop"}]}),
                    ],
                    _ => vec![
                        json!({"choices": [{"delta": {"content": "Subagent confirmed: subagent verified"}, "finish_reason": "stop"}]}),
                    ],
                };
                let body = responses
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    )
}

fn responses_stream_router(requests: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/responses",
        post(move |body: String| {
            let requests = Arc::clone(&requests);
            async move {
                let payload: Value =
                    serde_json::from_str(&body).expect("responses request body");
                requests.lock().expect("requests").push(payload);
                let body = concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"status\":\"in_progress\"}}\n\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
                    "data: {\"type\":\"response.content_part.added\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"delta\":\"Hello \"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"delta\":\"world\"}\n\n",
                    "data: {\"type\":\"response.content_part.done\",\"item_id\":\"msg-1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"Hello world\",\"annotations\":[]}}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\",\"annotations\":[]}]}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"msg-1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello world\",\"annotations\":[]}]}],\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}\n\n",
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], body.to_string()).into_response()
            }
        }),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_chat_completion_into_events_history_and_transcript() {
    let harness = Harness::start(chat_stream_router()).await;
    let entry = harness.enqueue("cm-success", "hi there");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let types = harness.event_types();
    assert_eq!(types.first().map(String::as_str), Some("user"));
    assert!(types.iter().any(|kind| kind == "delta"));
    assert!(types.iter().any(|kind| kind == "assistant_item"));
    assert!(types.iter().any(|kind| kind == "phase_complete"));
    assert_eq!(types.last().map(String::as_str), Some("result"));
    let first_delta = types
        .iter()
        .position(|kind| kind == "delta")
        .expect("streamed final delta");
    let result_event = types
        .iter()
        .position(|kind| kind == "result")
        .expect("result event");
    assert!(first_delta < result_event);

    let user_events = harness.events_of("user");
    assert_eq!(user_events.len(), 1);
    assert_eq!(
        user_events[0].get("eventId").and_then(Value::as_str),
        Some("user:cm-success")
    );
    let deltas = harness
        .events_of("delta")
        .iter()
        .filter_map(|event| event.get("delta").and_then(Value::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(deltas, ["Hello ".to_string(), "world".to_string()]);
    let assistant = harness.events_of("assistant_item");
    assert_eq!(
        assistant[0]
            .get("assistantItemText")
            .and_then(Value::as_str),
        Some("Hello world")
    );
    let result = harness.events_of("result");
    assert_eq!(result[0].get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        result[0].get("output").and_then(Value::as_str),
        Some("Hello world")
    );
    assert_eq!(
        result[0].get("effectiveModel").and_then(Value::as_str),
        Some("fake-model")
    );

    let history = harness.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, "user");
    let kind = history[0].kind.clone().expect("user kind");
    assert!(kind.starts_with("client_message_id:cm-success"));
    assert!(kind.contains("eff_model=fake-model"));
    assert_eq!(history[1].role, "ai");
    assert_eq!(history[1].text, "Hello world");
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Completed
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preserves_agent_origin_in_live_and_persisted_turn_metadata() {
    let harness = Harness::start(chat_stream_router()).await;
    let mut prompt = payload("Reviewer handoff");
    prompt.insert("origin".to_string(), json!("agent"));
    let entry = harness.enqueue_payload("cm-agent-origin", prompt);
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let user_event = harness
        .events_of("user")
        .into_iter()
        .next()
        .expect("user event");
    let live_kind = user_event
        .get("kind")
        .and_then(Value::as_str)
        .expect("live kind");
    assert!(live_kind.contains("origin=agent"), "kind={live_kind}");
    let history_kind = harness
        .history()
        .into_iter()
        .find(|entry| entry.role == "user")
        .and_then(|entry| entry.kind)
        .expect("history kind");
    assert!(history_kind.contains("origin=agent"), "kind={history_kind}");
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_lane_turn_persists_display_summary_while_sending_model_prompt() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let mut prompt = payload("Full model prompt with ads:review-verdict directive.");
    prompt.insert("origin".to_string(), json!("agent"));
    let base = harness.enqueue_payload("review-verdict:job-display", prompt);
    let mut turn = LaneTurn::from(base);
    turn.key = LaneTurnKey::AgentHandoff("review-verdict:job-display".to_string());
    turn.kind = LaneTurnKind::AgentHandoff;
    turn.history_display_text = Some("Verdict: PASS on PR #687 (job-display).".to_string());

    let outcome = harness
        .runner
        .run_lane_turn(turn, harness.context())
        .await
        .expect("run lane turn");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let history_entry = harness
        .history()
        .into_iter()
        .find(|entry| entry.role == "user")
        .expect("history entry");
    assert_eq!(
        history_entry.text,
        "Verdict: PASS on PR #687 (job-display)."
    );
    let body = {
        let captured = requests.lock().expect("requests");
        serde_json::to_string(&*captured).expect("serialize requests")
    };
    assert!(
        body.contains("Full model prompt with ads:review-verdict directive."),
        "upstream model request should receive the full dispatch-rendered prompt: {body}"
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn does_not_inject_legacy_role_profiles_and_exposes_generic_invoke_subagent() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    {
        let connection = harness.db.connect().expect("connection");
        connection
            .execute(
                "UPDATE role_profiles SET system_prompt = 'LEGACY_ACOPILOT_SYSTEM' WHERE role = 'acopilot'",
                [],
            )
            .expect("acopilot prompt");
        connection
            .execute(
                "UPDATE role_profiles SET system_prompt = 'LEGACY_REVIEWER_SYSTEM' WHERE role = 'reviewer'",
                [],
            )
            .expect("reviewer prompt");
    }

    let mut turn = LaneTurn::from(harness.enqueue("cm-generic-subagent", "hello"));
    turn.lane_namespace = ads_state::WEB_ACOPILOT_NAMESPACE.to_string();
    let outcome = harness
        .runner
        .run_lane_turn(turn, harness.context())
        .await
        .expect("turn");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let captured = {
        let guard = requests.lock().expect("requests");
        guard.clone()
    };
    assert_eq!(captured.len(), 1);
    let body = serde_json::to_string(&captured[0]).expect("serialize");
    assert!(!body.contains("LEGACY_ACOPILOT_SYSTEM"));
    assert!(!body.contains("LEGACY_REVIEWER_SYSTEM"));
    assert!(!body.contains("review_action"));
    assert!(body.contains("invoke_subagent"));
    harness.drain().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_scheduler_prompts_with_scheduler_owner_credentials() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    {
        let connection = harness.db.connect().expect("connection");
        UpstreamCredentialStore::with_pepper(PEPPER)
            .save(
                &connection,
                "scheduler",
                &UpstreamCredentials {
                    base_url: harness.base_url.clone(),
                    provider: "test".to_string(),
                    api_key: "scheduler-key".to_string(),
                },
                Some("prov-1"),
            )
            .expect("scheduler credentials");
    }

    let workspace_root = harness.workspace.to_string_lossy().to_string();
    let output = harness
        .runner
        .run_schedule_prompt(
            &workspace_root,
            "scheduler",
            "external-1",
            "scheduled hello",
        )
        .await
        .expect("scheduled prompt");
    assert_eq!(output, "Hello world");

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["content"]
                .as_str()
                .is_some_and(|content| content.contains("scheduled hello")))
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_upstream_http_failure_in_history_and_transcript() {
    let harness = Harness::start(chat_error_router()).await;
    let entry = harness.enqueue("cm-error", "fail please");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|message| message.contains("status 500"))
    );

    let errors = harness.events_of("error");
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("status 500"))
    );
    let history = harness.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].role, "status");
    assert_eq!(history[1].kind.as_deref(), Some("error"));
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Failed
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn surfaces_redacted_upstream_400_details_for_chat_and_responses() {
    let synthetic_bearer = ["tok_", "secret9876543210"].concat();
    for (wire_api, route_path) in [
        ("chat", "/v1/chat/completions"),
        ("responses", "/v1/responses"),
    ] {
        let bearer_for_route = synthetic_bearer.clone();
        let router = Router::new().route(
            route_path,
            post(move || {
                let bearer = bearer_for_route.clone();
                async move {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({
                            "error": {
                                "type": "invalid_request_error",
                                "message": format!(
                                    "unsupported parameter reasoning_effort for Bearer {bearer}"
                                )
                            }
                        })),
                    )
                        .into_response()
                }
            }),
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let harness = Harness::start_with_wire(router, wire_api, requests).await;
        let entry = harness.enqueue(&format!("cm-400-{wire_api}"), "trigger 400");
        let outcome = harness
            .runner
            .run_prompt(entry, harness.context())
            .await
            .expect("run prompt");
        assert!(!outcome.ok);
        let err = outcome.error.as_deref().unwrap_or_default();
        assert!(
            err.contains(
                "status 400: [invalid_request_error] unsupported parameter reasoning_effort"
            ),
            "wire_api={wire_api} unexpected error: {err}"
        );
        assert!(
            !err.contains(&synthetic_bearer),
            "wire_api={wire_api} leaked bearer token: {err}"
        );
        assert!(
            err.contains("Bearer [redacted]"),
            "wire_api={wire_api}: {err}"
        );
        harness.drain().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolves_auto_model_placeholder_to_default_saved_native_model() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let mut entry = harness.enqueue("cm-auto-model", "hello with auto");
    entry.payload.insert("model".to_string(), json!("auto"));
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(outcome.ok, "auto model must succeed: {:?}", outcome.error);
    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], json!("fake-model"));
    let history = harness.history();
    let meta = ads_state::parse_prompt_execution_metadata(history[0].kind.as_deref());
    assert_eq!(meta.model, None);
    assert_eq!(meta.effective_model.as_deref(), Some("fake-model"));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_records_interrupted_turn_and_error_history() {
    let harness = Harness::start(chat_hanging_router()).await;
    let entry = harness.enqueue("cm-cancel", "hang");
    let runner = Arc::clone(&harness.runner);
    let abort_entry = entry.clone();
    let context = harness.context();
    let task = tokio::spawn(async move { runner.run_prompt(entry, context).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    harness.runner.abort_run(&abort_entry);
    let outcome = task.await.expect("runner task").expect("run prompt");
    assert!(!outcome.ok);

    let errors = harness.events_of("error");
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].get("message").and_then(Value::as_str),
        Some("已中断，输出可能不完整")
    );
    let history = harness.history();
    assert_eq!(history.last().expect("history entry").role, "status");
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Cancelled
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restores_interrupted_continuation_and_closes_unknown_tool_calls() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let entry = harness.enqueue("cm-continuation", "continue");
    let transcript_id = transcript_id_for(&entry);
    {
        let connection = harness.db.connect().expect("connection");
        let store = NativeTranscriptStore::new(&connection, &[]);
        store
            .claim_transcript(&transcript_id, "old-writer")
            .expect("claim old transcript");
        store
            .begin_turn(BeginNativeTurn {
                transcript_id: transcript_id.clone(),
                turn_id: "old-turn".to_string(),
                messages: json!([
                    {"role": "user", "content": "edit it"},
                    {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": {"name": "apply_patch", "arguments": "{}"}
                        }]
                    }
                ]),
                entries: json!([]),
                provider: json!({"provider": "test", "model": "fake-model"}),
                writer_id: Some("old-writer".to_string()),
                incremental: false,
            })
            .expect("begin old turn");
    }

    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run continuation prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let body = requests.lock().expect("requests")[0].clone();
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages");
    assert!(messages.iter().any(|message| {
        message.get("role").and_then(Value::as_str) == Some("tool")
            && message.get("tool_call_id").and_then(Value::as_str) == Some("call-1")
            && message.get("nativeToolOutcome").is_none()
            && message
                .get("content")
                .and_then(Value::as_str)
                .and_then(|content| serde_json::from_str::<Value>(content).ok())
                .is_some_and(|content| {
                    content.get("status") == Some(&json!("unknown"))
                        && content.get("turn_status") == Some(&json!("interrupted"))
                })
    }));
    assert!(messages.iter().any(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|content| content.contains("not completed"))
    }));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executes_skill_tool_directives_after_the_model_turn() {
    let harness = Harness::start(chat_directive_router()).await;
    let entry = harness.enqueue("cm-directive", "remember this");
    let workspace = entry.workspace_root.clone();
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let expected = "Before directive\n\nAfter directive\n\ntool.memory.update: ok (add)";
    let result = &harness.events_of("result")[0];
    assert_eq!(result.get("output").and_then(Value::as_str), Some(expected));
    let history = harness.history();
    assert_eq!(
        history.last().map(|entry| entry.text.as_str()),
        Some(expected)
    );
    assert!(history.last().is_some_and(|entry| {
        !entry.text.contains("<<<tool.memory.update")
            && !entry.text.contains("remember directive\n>>>")
    }));

    let state_dir = harness.db.path().parent().expect("state dir");
    let memory_path = workspace_state_path_in(state_dir, &workspace, "memory.md");
    let memory = fs::read_to_string(memory_path).expect("memory file");
    assert!(memory.contains("remember directive"));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_responses_completion_and_replays_scoped_output() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        responses_stream_router(Arc::clone(&requests)),
        "responses",
        Arc::clone(&requests),
    )
    .await;

    let entry = harness.enqueue("cm-responses-1", "hi there");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run first prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let deltas = harness
        .events_of("delta")
        .iter()
        .filter_map(|event| event.get("delta").and_then(Value::as_str))
        .collect::<String>();
    assert_eq!(deltas, "Hello world");
    let result = harness.events_of("result");
    assert_eq!(
        result[0].get("output").and_then(Value::as_str),
        Some("Hello world")
    );
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Completed
    );

    let history = harness.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].text, "Hello world");

    let messages = harness.transcript_messages();
    assert_eq!(messages.len(), 2);
    let sidecar = messages[1]
        .get("nativeResponses")
        .expect("native responses sidecar");
    assert!(
        sidecar
            .get("scope")
            .and_then(Value::as_str)
            .is_some_and(|scope| scope.len() == 64)
    );
    assert_eq!(
        sidecar
            .get("output")
            .and_then(Value::as_array)
            .and_then(|output| output.first())
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str),
        Some("msg-1")
    );

    let second = harness.enqueue("cm-responses-2", "continue");
    let outcome = harness
        .runner
        .run_prompt(second, harness.context())
        .await
        .expect("run second prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1].get("stream").and_then(Value::as_bool), Some(true));
    assert_eq!(bodies[1].get("store").and_then(Value::as_bool), Some(false));
    let replay = bodies[1]
        .get("input")
        .and_then(Value::as_array)
        .and_then(|input| {
            input
                .iter()
                .find(|item| item.get("id").and_then(Value::as_str) == Some("msg-1"))
        })
        .expect("scoped Responses replay item");
    assert_eq!(replay.get("type").and_then(Value::as_str), Some("message"));
    assert_eq!(
        replay
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .and_then(|part| part.get("text"))
            .and_then(Value::as_str),
        Some("Hello world")
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executes_multi_round_tool_calls_and_persists_evidence() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_tool_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    fs::write(harness.workspace.join("notes.txt"), "alpha\nbeta\n").expect("notes");

    let entry = harness.enqueue("cm-tools", "read and patch");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    assert_eq!(
        fs::read_to_string(harness.workspace.join("created.txt")).expect("created file"),
        "created by the tool loop\n"
    );
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Completed
    );
    let messages = harness.transcript_messages();
    assert_eq!(
        messages
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "tool", "assistant"]
    );
    let entries = harness.transcript_entries();
    let kinds = entries
        .iter()
        .filter_map(|entry| entry.get("kind").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            "message",
            "message",
            "message",
            "file_change",
            "message",
            "message"
        ]
    );
    assert!(entries.iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some("file_change")
            && entry
                .get("changes")
                .and_then(Value::as_array)
                .is_some_and(|changes| {
                    changes.iter().any(|change| {
                        change.get("kind").and_then(Value::as_str) == Some("add")
                            && change.get("path").and_then(Value::as_str) == Some("created.txt")
                    })
                })
    }));
    assert_eq!(harness.history().last().expect("history").text, "done");
    assert_eq!(
        harness.events_of("result")[0]
            .get("output")
            .and_then(Value::as_str),
        Some("done")
    );

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 2);
    let tool_names = bodies[0]
        .get("tools")
        .and_then(Value::as_array)
        .expect("tools")
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>();
    assert!(tool_names.contains(&"read_file"));
    assert!(tool_names.contains(&"exec_command"));
    assert!(tool_names.contains(&"invoke_subagent"));
    let second_roles = bodies[1]
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages")
        .iter()
        .filter_map(|message| message.get("role").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(second_roles, vec!["user", "assistant", "tool", "tool"]);
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaces_a_premature_final_answer_with_a_synthetic_wait() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_pending_command_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let entry = harness.enqueue("cm-pending-command", "run and wait");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    let result = &harness.events_of("result")[0];
    assert_eq!(
        result.get("output").and_then(Value::as_str),
        Some("command complete")
    );
    assert!(
        !serde_json::to_string(&harness.events_of("result"))
            .expect("events")
            .contains("too early")
    );
    let serialized_events = serde_json::to_string(&harness.all_events()).expect("events");
    assert!(!serialized_events.contains("I need to inspect the process before waiting."));
    assert!(!serialized_events.contains("too early"));
    let command_events = harness.events_of("command");
    assert!(command_events.iter().any(|event| {
        event
            .get("command")
            .and_then(|command| command.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|command| {
                command.starts_with("/bin/sh -c ") && command.contains("printf 'finished")
            })
    }));
    let history_text = serde_json::to_string(&harness.history()).expect("history");
    assert!(!history_text.contains("I need to inspect the process before waiting."));

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 3);
    let wait_call = bodies[2]
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages")
        .iter()
        .filter_map(|message| message.get("tool_calls").and_then(Value::as_array))
        .flatten()
        .find(|call| {
            call.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                == Some("wait_command")
        })
        .expect("synthetic wait command");
    assert!(
        wait_call
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with("wait-"))
    );
    let entries = harness.transcript_entries();
    assert!(entries.iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some("command")
            && entry.get("status").and_then(Value::as_str) == Some("completed")
            && entry.get("exitCode").and_then(Value::as_i64) == Some(0)
            && entry
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| output.contains("finished"))
    }));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_frames_natural_language_as_a_shell_command() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_natural_language_command_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let entry = harness.enqueue("cm-invalid-command", "show the logs");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    let serialized_events = serde_json::to_string(&harness.all_events()).expect("events");
    assert!(
        !serialized_events.contains("I should inspect the logs before acting."),
        "{serialized_events}"
    );
    assert!(harness.events_of("command").is_empty());
    assert_eq!(
        harness.events_of("result")[0]
            .get("output")
            .and_then(Value::as_str),
        Some("invalid command rejected")
    );
    harness.drain().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_relative_commands_with_the_effective_cwd() {
    use std::os::unix::fs::PermissionsExt;

    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_relative_command_router(
            Arc::clone(&requests),
            json!({"cmd": "./script.sh", "cwd": "nested"}),
        ),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let nested = harness.workspace.join("nested");
    fs::create_dir_all(&nested).expect("nested directory");
    let script = nested.join("script.sh");
    fs::write(&script, "#!/bin/sh\nprintf 'nested-ok\\n'\n").expect("nested script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("permissions");

    let entry = harness.enqueue("cm-relative-command", "run nested script");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let commands = harness.events_of("command");
    assert!(commands.iter().any(|event| {
        event
            .get("command")
            .and_then(|command| command.get("command"))
            .and_then(Value::as_str)
            == Some("./script.sh")
    }));
    assert!(harness.transcript_entries().iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some("command")
            && entry.get("command").and_then(Value::as_str) == Some("./script.sh")
            && entry
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| output.contains("nested-ok"))
    }));
    harness.drain().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_relative_commands_after_cd() {
    use std::os::unix::fs::PermissionsExt;

    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_relative_command_router(
            Arc::clone(&requests),
            json!({"cmd": "cd nested && ./script.sh"}),
        ),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    let nested = harness.workspace.join("nested");
    fs::create_dir_all(&nested).expect("nested directory");
    let script = nested.join("script.sh");
    fs::write(&script, "#!/bin/sh\nprintf 'cd-ok\\n'\n").expect("nested script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("permissions");

    let entry = harness.enqueue("cm-cd-command", "cd then run script");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    assert!(harness.events_of("command").iter().any(|event| {
        event
            .get("command")
            .and_then(|command| command.get("command"))
            .and_then(Value::as_str)
            == Some("cd nested && ./script.sh")
    }));
    assert!(harness.transcript_entries().iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some("command")
            && entry.get("command").and_then(Value::as_str) == Some("cd nested && ./script.sh")
            && entry
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| output.contains("cd-ok"))
    }));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_argv_commands_with_shell_metacharacters() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_relative_command_router(
            Arc::clone(&requests),
            json!({"cmd": "printf", "args": ["foo|bar; baz"]}),
        ),
        "chat",
        Arc::clone(&requests),
    )
    .await;

    let entry = harness.enqueue("cm-argv-command", "printf an argument");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    assert!(harness.events_of("command").iter().any(|event| {
        event
            .get("command")
            .and_then(|command| command.get("command"))
            .and_then(Value::as_str)
            == Some("printf foo|bar; baz")
    }));
    assert!(harness.transcript_entries().iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some("command")
            && entry.get("command").and_then(Value::as_str) == Some("printf foo|bar; baz")
            && entry
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| output.contains("foo|bar; baz"))
    }));
    harness.drain().await;
}

struct PromptMiddleware {
    prompts: Arc<Mutex<Vec<String>>>,
    replies: Arc<Mutex<Vec<String>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl AdsMiddleware for PromptMiddleware {
    fn name(&self) -> &str {
        "promptMiddleware"
    }

    fn on_before_input<'a>(
        &'a self,
        ctx: &'a mut TurnContext,
    ) -> MiddlewareFuture<'a, Option<String>> {
        Box::pin(async move {
            self.prompts
                .lock()
                .expect("prompts")
                .push(ctx.prompt.clone());
            Some(format!("[middleware] {}", ctx.prompt))
        })
    }

    fn on_after_output<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        assistant_reply: &'a str,
    ) -> MiddlewareFuture<'a, ()> {
        Box::pin(async move {
            self.replies
                .lock()
                .expect("replies")
                .push(assistant_reply.to_string());
        })
    }

    fn on_turn_error<'a>(
        &'a self,
        _ctx: &'a TurnContext,
        error: &'a str,
    ) -> MiddlewareFuture<'a, ()> {
        Box::pin(async move {
            self.errors.lock().expect("errors").push(error.to_string());
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applies_middleware_to_the_prompt_and_final_reply() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(Vec::new()));
    let errors = Arc::new(Mutex::new(Vec::new()));
    let middleware = MiddlewarePipeline::new().with(Arc::new(PromptMiddleware {
        prompts: Arc::clone(&prompts),
        replies: Arc::clone(&replies),
        errors: Arc::clone(&errors),
    }));
    let harness = Harness::start_with_middleware(
        chat_stream_router_captured(Arc::clone(&requests)),
        requests,
        middleware,
    )
    .await;
    let entry = harness.enqueue("cm-middleware", "hi");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    assert_eq!(
        prompts.lock().expect("prompts").as_slice(),
        ["hi".to_string()]
    );
    assert_eq!(
        replies.lock().expect("replies").as_slice(),
        ["Hello world".to_string()]
    );
    assert!(errors.lock().expect("errors").is_empty());
    let body = &harness.request_bodies()[0];
    let user_message = body
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages")
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .expect("user message");
    assert_eq!(
        user_message.get("content").and_then(Value::as_str),
        Some("[middleware] hi")
    );
    harness.drain().await;
}

type CfMemCaptures = Arc<Mutex<Vec<(String, Value)>>>;

fn cfmem_router(requests: CfMemCaptures) -> Router {
    async fn context(State(requests): State<CfMemCaptures>, body: String) -> impl IntoResponse {
        requests.lock().expect("cfmem requests").push((
            "context".to_string(),
            serde_json::from_str(&body).expect("context json"),
        ));
        axum::Json(json!({"claims": [{"canonical_text": "remember the tests"}]}))
    }
    async fn ingest(State(requests): State<CfMemCaptures>, body: String) -> impl IntoResponse {
        requests.lock().expect("cfmem requests").push((
            "ingest".to_string(),
            serde_json::from_str(&body).expect("ingest json"),
        ));
        axum::Json(json!({"ok": true}))
    }
    Router::new()
        .route("/memory/context", post(context))
        .route("/memory/profile/ingest", post(ingest))
        .with_state(requests)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recalls_and_ingests_cfmem_through_the_middleware_pipeline() {
    let cfmem_requests = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind cfmem");
    let address = listener.local_addr().expect("cfmem address");
    let cfmem_requests_for_server = Arc::clone(&cfmem_requests);
    let cfmem = tokio::spawn(async move {
        let _ = axum::serve(listener, cfmem_router(cfmem_requests_for_server)).await;
    });
    let client = CfMemClient::new(
        &format!("http://{address}"),
        "secret-key",
        Some(2),
        Some(1_000),
    )
    .expect("cfmem client");
    let middleware =
        MiddlewarePipeline::new().with(Arc::new(CfMemMiddleware::new(Arc::new(client))));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_middleware(
        chat_stream_router_captured(Arc::clone(&requests)),
        Arc::clone(&requests),
        middleware,
    )
    .await;
    fs::create_dir_all(harness.workspace.join(".git")).expect("git marker");
    let entry = harness.enqueue("cm-cfmem", "hi there");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let body = requests.lock().expect("requests")[0].clone();
    let user = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .expect("user content");
    assert!(user.starts_with("hi there\n\n"));
    assert!(user.ends_with("<recalled_memory>\n- remember the tests\n</recalled_memory>"));

    tokio::time::sleep(Duration::from_millis(100)).await;
    let captured = cfmem_requests.lock().expect("cfmem requests").clone();
    assert_eq!(captured[0].0, "context");
    assert_eq!(captured[0].1["query"], "hi there");
    assert_eq!(captured[0].1["limit"], 2);
    assert!(captured.iter().any(|(kind, body)| {
        kind == "ingest" && body["role"] == "user" && body["text"] == "hi there"
    }));
    assert!(
        captured
            .iter()
            .any(|(kind, body)| { kind == "ingest" && body["role"] == "assistant" })
    );
    cfmem.abort();
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executes_generic_invoke_subagent_and_streams_subagent_events() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_subagent_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    fs::write(harness.workspace.join("hello.txt"), "subagent verified\n").expect("write hello.txt");

    let entry = harness.enqueue("cm-subagent", "delegate file check");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());

    let result = &harness.events_of("result")[0];
    assert_eq!(
        result.get("output").and_then(Value::as_str),
        Some("Subagent confirmed: subagent verified")
    );

    let subagent_events = harness.events_of("subagent");
    assert!(
        subagent_events.len() >= 3,
        "expected running + step + completed subagent events, got {}",
        subagent_events.len()
    );
    let expected_child_session_id =
        ads_state::subagent_chat_session_id("cm-subagent", "subagent-call-1");
    assert_eq!(subagent_events[0]["eventId"], "subagent:subagent-call-1");
    assert_eq!(subagent_events[0]["revision"], 1);
    assert_eq!(subagent_events[0]["subagent"]["status"], "running");
    assert_eq!(subagent_events[0]["subagent"]["role"], "research");
    assert_eq!(subagent_events[0]["subagent"]["title"], "Inspect hello.txt");
    assert_eq!(
        subagent_events[0]["subagent"]["childSessionId"],
        expected_child_session_id
    );
    assert_eq!(subagent_events[0]["subagent"]["readOnly"], true);
    assert_eq!(
        subagent_events[0]["subagent"]["transcriptMode"],
        ads_state::SUBAGENT_TRANSCRIPT_FULL_STREAM
    );

    let final_event = subagent_events.last().expect("final subagent event");
    assert_eq!(final_event["subagent"]["status"], "completed");
    assert_eq!(
        final_event["subagent"]["output"],
        "hello.txt contains: subagent verified"
    );
    let steps = final_event["subagent"]["steps"]
        .as_array()
        .expect("subagent steps");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["kind"], "read");
    assert_eq!(steps[0]["status"], "completed");
    assert!(
        steps[0]["title"]
            .as_str()
            .unwrap_or("")
            .contains("hello.txt")
    );

    // Verify full-fidelity child thread events streamed to childSessionId.
    let child_events = harness.events_of("subagent_child_event");
    assert!(
        child_events
            .iter()
            .all(|e| e["childSessionId"] == expected_child_session_id),
        "all child events must route to the deterministic childSessionId"
    );
    let child_types: Vec<&str> = child_events
        .iter()
        .filter_map(|e| e["event"]["type"].as_str())
        .collect();
    assert!(child_types.contains(&"user"));
    assert!(child_types.contains(&"in_flight"));
    assert!(child_types.contains(&"thought"));
    assert!(child_types.contains(&"command"));
    assert!(child_types.contains(&"delta"));
    assert!(child_types.contains(&"assistant_item"));
    assert!(child_types.contains(&"result"));

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 4);
    // Strict LLM context isolation: child messages must not contain parent prompt text.
    let child_messages_json = bodies[1]["messages"].to_string();
    assert!(!child_messages_json.contains("delegate file check"));
    assert!(child_messages_json.contains("Read hello.txt and report its contents."));
    let child_tools: Vec<&str> = bodies[1]["tools"]
        .as_array()
        .expect("child tools")
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(child_tools.contains(&"read_file"));
    assert!(child_tools.contains(&"search"));
    assert!(!child_tools.contains(&"invoke_subagent"));
    assert!(!child_tools.contains(&"apply_patch"));
    assert!(!child_tools.contains(&"exec_command"));

    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_unsupported_tool_calls_before_contacting_the_provider() {
    let harness = Harness::start(chat_stream_router()).await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"toolCalls": "unsupported"}
    }));
    let entry = harness.enqueue("cm-tool-capability", "hello");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("toolCalls")),
        "unexpected error: {:?}",
        outcome.error
    );
    assert!(harness.request_bodies().is_empty());
    assert!(harness.events_of("error").iter().any(|event| {
        event
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("toolCalls"))
    }));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_unsupported_streaming_before_contacting_the_provider() {
    let harness = Harness::start(chat_stream_router()).await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"streaming": "unsupported"}
    }));
    let entry = harness.enqueue("cm-stream-capability", "hello");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("streaming")),
        "unexpected error: {:?}",
        outcome.error
    );
    assert!(harness.request_bodies().is_empty());
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_images_when_the_provider_marks_image_input_unsupported() {
    let harness = Harness::start(chat_stream_router()).await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"imageInput": "unsupported"}
    }));
    let mut image_payload = payload("look at this");
    image_payload.insert(
        "images".to_string(),
        json!([{"data": "data:image/png;base64,iVBORw0KGgo="}]),
    );
    let entry = harness.enqueue_payload("cm-image-capability", image_payload);
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("imageInput")),
        "unexpected error: {:?}",
        outcome.error
    );
    assert!(harness.request_bodies().is_empty());
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn omits_usage_options_when_the_provider_marks_usage_unsupported() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        requests,
    )
    .await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"usage": "unsupported"}
    }));
    let entry = harness.enqueue("cm-usage-capability", "hello");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert_eq!(outcome, PromptQueueRunOutcome::success());
    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].get("stream_options").is_none());
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_parallel_tool_calls_when_capability_is_unknown() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_parallel_tool_router_captured(Arc::clone(&requests)),
        "chat",
        requests,
    )
    .await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"parallelToolCalls": "unknown"}
    }));
    let entry = harness.enqueue("cm-parallel-unknown", "read twice");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("parallel tool calls")),
        "unexpected error: {:?}",
        outcome.error
    );
    assert!(
        harness.request_bodies()[0]
            .get("parallel_tool_calls")
            .is_none()
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_parallel_tool_calls_when_the_model_config_marks_them_unsupported() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_parallel_tool_router_captured(Arc::clone(&requests)),
        "chat",
        requests,
    )
    .await;
    harness.set_model_config_json(json!({
        "max_output_tokens": 1024,
        "capabilities": {"parallelToolCalls": false}
    }));
    let entry = harness.enqueue("cm-parallel-tools", "read twice");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(!outcome.ok, "parallel tool calls must fail the turn");
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("parallel tool calls")),
        "unexpected error: {:?}",
        outcome.error
    );
    assert_eq!(
        harness.request_bodies()[0]
            .get("parallel_tool_calls")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Failed
    );
    assert!(harness.events_of("error").iter().any(|event| {
        event
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("parallel tool calls"))
    }));
    harness.drain().await;
}

fn tool_batch_count(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| !calls.is_empty())
        })
        .count()
}

fn has_message_text(messages: &[Value], needle: &str) -> bool {
    messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains(needle))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_transient_upstream_failures_before_any_side_effect() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_retry(
        chat_retry_once_router(Arc::clone(&requests)),
        Arc::clone(&requests),
        1,
        vec![0],
    )
    .await;

    let entry = harness.enqueue("cm-retry", "retry please");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(outcome.ok, "unexpected error: {:?}", outcome.error);
    assert_eq!(harness.request_bodies().len(), 2);

    let retries = harness.events_of("retry");
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].get("retryCount"), Some(&json!(1)));
    assert_eq!(retries[0].get("nextAttempt"), Some(&json!(2)));
    assert_eq!(retries[0].get("maxAttempts"), Some(&json!(2)));
    assert_eq!(retries[0].get("delayMs"), Some(&json!(0)));
    assert_eq!(harness.history().last().expect("history").text, "recovered");
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_subsequent_round_without_replaying_prior_tool_calls() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().route(
        "/v1/chat/completions",
        post({
            let requests = Arc::clone(&requests);
            move |body: String| {
                let requests = Arc::clone(&requests);
                async move {
                    let payload: Value = serde_json::from_str(&body).expect("chat request body");
                    let attempt = {
                        let mut requests = requests.lock().expect("requests");
                        requests.push(payload);
                        requests.len()
                    };
                    if attempt == 1 {
                        let responses = [
                            json!({"choices": [{"delta": {"tool_calls": [
                                {"index": 0, "type": "function", "id": "read-1", "function": {"name": "read_file", "arguments": json!({"file": "notes.txt"}).to_string()}}
                            ]}, "finish_reason": null}]}),
                            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                        ];
                        let body = responses
                            .into_iter()
                            .map(|value| format!("data: {value}\n\n"))
                            .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                            .collect::<String>();
                        return ([(header::CONTENT_TYPE, "text/event-stream")], body)
                            .into_response();
                    }
                    if attempt == 2 {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "temporary upstream failure",
                        )
                            .into_response();
                    }
                    let responses = [
                        json!({"choices": [{"delta": {"content": "Recovered after tool round"}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                    ];
                    let body = responses
                        .into_iter()
                        .map(|value| format!("data: {value}\n\n"))
                        .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                        .collect::<String>();
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            }
        }),
    );
    let harness = Harness::start_with_retry(router, Arc::clone(&requests), 2, vec![0, 0, 0]).await;
    fs::write(harness.workspace.join("notes.txt"), "alpha\nbeta\n").expect("notes");

    let entry = harness.enqueue("cm-tool-retry", "read then recover");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(
        outcome.ok,
        "expected round 2 retry to recover: {:?}",
        outcome.error
    );
    let bodies = harness.request_bodies();
    assert_eq!(
        bodies.len(),
        3,
        "round 0 tool + round 1 500 + round 1 retry"
    );
    assert_eq!(harness.events_of("retry").len(), 1);
    // Round 0 tool result is preserved in round 1 retry without re-invoking the tool.
    let tool_messages = bodies[2]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .count();
    assert_eq!(tool_messages, 1);
    assert_eq!(
        harness.transcript_status(),
        NativeTranscriptTurnStatus::Completed
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_premature_sse_eof_on_chat_and_responses() {
    // 1. Chat SSE stream terminates without `data: [DONE]` on attempt 1 -> retried as transient.
    let chat_requests = Arc::new(Mutex::new(Vec::new()));
    let chat_router = Router::new().route(
        "/v1/chat/completions",
        post({
            let requests = Arc::clone(&chat_requests);
            move |body: String| {
                let requests = Arc::clone(&requests);
                async move {
                    let payload: Value = serde_json::from_str(&body).expect("chat body");
                    let attempt = {
                        let mut guard = requests.lock().expect("requests");
                        guard.push(payload);
                        guard.len()
                    };
                    if attempt == 1 {
                        let truncated = format!(
                            "data: {}\n\n",
                            json!({"choices": [{"delta": {"content": "partial"}, "finish_reason": null}]})
                        );
                        return ([(header::CONTENT_TYPE, "text/event-stream")], truncated)
                            .into_response();
                    }
                    let body = format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices": [{"delta": {"content": "chat eof recovered"}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
                    );
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            }
        }),
    );
    let chat_harness =
        Harness::start_with_retry(chat_router, Arc::clone(&chat_requests), 2, vec![0, 0]).await;
    let chat_entry = chat_harness.enqueue("cm-chat-eof", "survive chat eof");
    let chat_outcome = chat_harness
        .runner
        .run_prompt(chat_entry, chat_harness.context())
        .await
        .expect("chat eof run");
    assert!(
        chat_outcome.ok,
        "premature chat SSE EOF must retry as transient: {:?}",
        chat_outcome.error
    );
    assert_eq!(chat_harness.request_bodies().len(), 2);
    assert_eq!(chat_harness.events_of("retry").len(), 1);
    chat_harness.drain().await;

    // 2. Responses SSE stream terminates before `response.completed` on attempt 1 -> retried as transient.
    let resp_requests = Arc::new(Mutex::new(Vec::new()));
    let resp_router = Router::new().route(
        "/v1/responses",
        post({
            let requests = Arc::clone(&resp_requests);
            move |body: String| {
                let requests = Arc::clone(&requests);
                async move {
                    let payload: Value = serde_json::from_str(&body).expect("responses body");
                    let attempt = {
                        let mut guard = requests.lock().expect("requests");
                        guard.push(payload);
                        guard.len()
                    };
                    if attempt == 1 {
                        // Proxy closed stream right after response.created before any delta.
                        let truncated = format!(
                            "data: {}\n\n",
                            json!({"type": "response.created", "response": {"id": "resp-1", "status": "in_progress"}})
                        );
                        return ([(header::CONTENT_TYPE, "text/event-stream")], truncated)
                            .into_response();
                    }
                    let completed = format!(
                        "data: {}\n\n",
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp-2",
                                "status": "completed",
                                "output": [{
                                    "type": "message",
                                    "id": "msg-2",
                                    "role": "assistant",
                                    "status": "completed",
                                    "content": [{"type": "output_text", "text": "responses eof recovered", "annotations": []}]
                                }]
                            }
                        })
                    );
                    ([(header::CONTENT_TYPE, "text/event-stream")], completed).into_response()
                }
            }
        }),
    );
    let resp_harness =
        Harness::start_with_wire(resp_router, "responses", Arc::clone(&resp_requests)).await;
    let resp_entry = resp_harness.enqueue("cm-resp-eof", "survive responses eof");
    let resp_outcome = resp_harness
        .runner
        .run_prompt(resp_entry, resp_harness.context())
        .await
        .expect("responses eof run");
    assert!(
        resp_outcome.ok,
        "premature responses SSE EOF must retry as transient: {:?}",
        resp_outcome.error
    );
    assert_eq!(resp_harness.request_bodies().len(), 2);
    assert_eq!(resp_harness.events_of("retry").len(), 1);
    resp_harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_chunk_stream_idle_timeout_classifies_as_transient_and_recovers() {
    let attempts = Arc::new(Mutex::new(0usize));
    let router = Router::new().route(
        "/v1/chat/completions",
        post({
            let attempts = Arc::clone(&attempts);
            move || {
                let attempts = Arc::clone(&attempts);
                async move {
                    let attempt = {
                        let mut guard = attempts.lock().expect("attempts");
                        *guard += 1;
                        *guard
                    };
                    if attempt == 1 {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    let body = format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices": [{"delta": {"content": "recovered from idle stream"}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})
                    );
                    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let request = ads_native::NativeCompletionRequest {
        wire_api: ads_native::WireApi::Chat,
        base_url: format!("http://{addr}/v1"),
        api_key: "test-key".to_string(),
        model: "test-model".to_string(),
        messages: vec![ads_native::NativeChatMessage::text("user", "ping")],
        tools: Vec::new(),
        streaming: true,
        output_schema: None,
        options: ads_native::NativeRequestOptions {
            stream_idle_timeout: Some(Duration::from_millis(120)),
            ..Default::default()
        },
    };
    let cancellation = ads_native::Cancellation::new();
    let first_err = ads_native::complete_native_model(&request, &cancellation, None)
        .await
        .expect_err("first stalled attempt should hit stream idle timeout");
    assert!(
        ads_native::is_retryable_model_error(&first_err),
        "stream idle timeout must be retryable: {first_err:?}"
    );
    let second = ads_native::complete_native_model(&request, &cancellation, None)
        .await
        .expect("second attempt succeeds");
    assert_eq!(second.text, "recovered from idle stream");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compacts_closed_tool_batches_and_persists_the_projection() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_compaction_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    fs::write(harness.workspace.join("large.txt"), "x".repeat(10_000)).expect("large file");
    harness.set_model_config_json(json!({
        "max_input_tokens": 12_000,
        "max_output_tokens": 1_000
    }));

    let entry = harness.enqueue("cm-compact", "read repeatedly");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(outcome.ok, "unexpected error: {:?}", outcome.error);

    let bodies = harness.request_bodies();
    assert_eq!(bodies.len(), 5);
    let summary_index = bodies
        .iter()
        .position(|body| body.get("tools").is_none())
        .expect("summary request");
    let summary_messages = bodies[summary_index]
        .get("messages")
        .and_then(Value::as_array)
        .expect("summary messages");
    assert!(has_message_text(
        summary_messages,
        "Summarize execution evidence"
    ));

    let final_messages = bodies
        .last()
        .and_then(|body| body.get("messages"))
        .and_then(Value::as_array)
        .expect("final messages");
    assert_eq!(tool_batch_count(final_messages), 2);
    assert!(has_message_text(
        final_messages,
        "[Execution summary; not completion]"
    ));

    let stored = harness.transcript_messages();
    assert_eq!(tool_batch_count(&stored), 2);
    assert!(has_message_text(
        &stored,
        "[Execution summary; not completion]"
    ));
    let projection = harness.transcript_projection_messages();
    assert_eq!(tool_batch_count(&projection), 2);
    assert_eq!(
        projection
            .iter()
            .filter(|message| {
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains("[Execution summary; not completion]"))
            })
            .count(),
        1
    );
    assert!(harness.events_of("context").iter().any(|event| {
        event
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.contains("-compact-"))
    }));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn carries_a_persisted_execution_summary_into_the_next_turn() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_compaction_router(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;
    fs::write(harness.workspace.join("large.txt"), "x".repeat(10_000)).expect("large file");
    harness.set_model_config_json(json!({
        "max_input_tokens": 12_000,
        "max_output_tokens": 1_000
    }));

    let first = harness.enqueue("cm-compact-first", "first task");
    let first_outcome = harness
        .runner
        .run_prompt(first, harness.context())
        .await
        .expect("run first prompt");
    assert!(
        first_outcome.ok,
        "unexpected error: {:?}",
        first_outcome.error
    );
    let first_request_count = harness.request_bodies().len();

    let second = harness.enqueue("cm-compact-second", "follow up task");
    let second_outcome = harness
        .runner
        .run_prompt(second, harness.context())
        .await
        .expect("run second prompt");
    assert!(
        second_outcome.ok,
        "unexpected error: {:?}",
        second_outcome.error
    );

    let bodies = harness.request_bodies();
    assert!(bodies.len() > first_request_count);
    let second_turn_messages = bodies
        .last()
        .and_then(|body| body.get("messages"))
        .and_then(Value::as_array)
        .expect("second turn messages");
    assert!(has_message_text(second_turn_messages, "first task"));
    assert!(has_message_text(second_turn_messages, "follow up task"));
    assert_eq!(
        second_turn_messages
            .iter()
            .filter(|message| {
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| content.contains("[Execution summary; not completion]"))
            })
            .count(),
        1
    );
    assert!(has_message_text(
        second_turn_messages,
        "Read the first evidence batch."
    ));
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_transient_failure_during_compaction_summary() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests_for_router = Arc::clone(&requests);
    let summary_attempts_for_router = Arc::clone(&summary_attempts);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests_for_router);
            let summary_attempts = Arc::clone(&summary_attempts_for_router);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let is_summary = payload.get("tools").is_none();
                let round = {
                    let mut requests = requests.lock().expect("requests");
                    requests.push(payload);
                    requests.len()
                };
                if is_summary {
                    let attempt = summary_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt <= 2 {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            "temporary summary outage",
                        )
                            .into_response();
                    }
                    let body = json!({
                        "choices": [{
                            "message": {"role": "assistant", "content": "Recovered summary after transient 503."},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 8, "total_tokens": 58}
                    })
                    .to_string();
                    return ([(header::CONTENT_TYPE, "application/json")], body).into_response();
                }
                let responses = if round <= 3 {
                    vec![
                        json!({"choices": [{"delta": {"tool_calls": [
                            {"index": 0, "type": "function", "id": format!("read-{round}"), "function": {"name": "read_file", "arguments": json!({"file": "large.txt"}).to_string()}}
                        ]}, "finish_reason": null}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    ]
                } else {
                    vec![
                        json!({"choices": [{"delta": {"content": "done after retried compaction"}, "finish_reason": "stop"}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 3, "total_tokens": 23}}),
                    ]
                };
                let body = responses
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    );

    let harness = Harness::start_with_retry(
        router,
        Arc::clone(&requests),
        ads_native::DEFAULT_RETRY_COUNT,
        vec![0, 0, 0],
    )
    .await;
    fs::write(harness.workspace.join("large.txt"), "x".repeat(10_000)).expect("large file");
    harness.set_model_config_json(json!({
        "max_input_tokens": 12_000,
        "max_output_tokens": 1_000
    }));

    let entry = harness.enqueue("cm-compact-retry", "read repeatedly");
    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run prompt");
    assert!(outcome.ok, "unexpected error: {:?}", outcome.error);
    assert_eq!(
        summary_attempts.load(std::sync::atomic::Ordering::SeqCst),
        3
    );
    assert_eq!(harness.events_of("retry").len(), 2);
    assert_eq!(
        harness.history().last().expect("history").text,
        "done after retried compaction"
    );
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_execution_turn_timing_excluding_queue_wait_on_completed_and_cancelled_turns() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().route(
        "/v1/chat/completions",
        post({
            let requests = Arc::clone(&requests);
            move |body: String| {
                let requests = Arc::clone(&requests);
                async move {
                    let payload: Value = serde_json::from_str(&body).expect("chat request body");
                    requests.lock().expect("requests").push(payload);
                    let body = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"timed answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    ([(header::CONTENT_TYPE, "text/event-stream")], body.to_string()).into_response()
                }
            }
        }),
    );

    let harness = Harness::start(router).await;
    let mut entry = harness.enqueue("cm-timed-complete", "measure execution");
    let now = ads_contract::time::now_unix_millis();
    // Simulate a prompt that waited 25s in the queue before execution started.
    let exec_started_at = now - 500;
    entry.created_at = now - 25_500;
    entry.started_at = Some(exec_started_at);

    let outcome = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run timed prompt");
    assert!(outcome.ok, "unexpected error: {:?}", outcome.error);

    let in_flight = harness
        .events_of("in_flight")
        .into_iter()
        .next()
        .expect("in_flight event");
    assert_eq!(in_flight["clientMessageId"], json!("cm-timed-complete"));
    assert_eq!(in_flight["startedAt"], json!(exec_started_at));

    let result = harness
        .events_of("result")
        .into_iter()
        .next()
        .expect("result event");
    assert_eq!(result["clientMessageId"], json!("cm-timed-complete"));
    assert_eq!(result["outcome"], json!("completed"));
    assert_eq!(result["startedAt"], json!(exec_started_at));
    let completed_at = result["completedAt"].as_i64().expect("result completedAt");
    let elapsed_ms = result["elapsedMs"].as_i64().expect("result elapsedMs");
    assert_eq!(result["ts"].as_i64(), Some(completed_at));
    assert_eq!(elapsed_ms, completed_at - exec_started_at);
    assert!(
        elapsed_ms < 20_000,
        "elapsedMs must reflect execution start, not 25s queue wait: {elapsed_ms}"
    );

    let history = harness.history();
    let user_entry = history
        .iter()
        .find(|item| {
            item.role == "user"
                && ads_state::history_client_message_id(item.kind.as_deref()) == "cm-timed-complete"
        })
        .expect("persisted user entry");
    let meta = ads_state::parse_prompt_execution_metadata(user_entry.kind.as_deref());
    assert_eq!(meta.turn_started_at, Some(exec_started_at));
    assert_eq!(meta.turn_completed_at, Some(completed_at));
    assert_eq!(meta.turn_outcome.as_deref(), Some("completed"));
    harness.drain().await;

    // Cancelled turn persists outcome="stopped" and emits aborted=true + timing on error frame.
    let cancel_harness = Harness::start(chat_hanging_router()).await;
    let mut cancel_entry = cancel_harness.enqueue("cm-timed-cancel", "hang forever");
    let cancel_started_at = ads_contract::time::now_unix_millis() - 200;
    cancel_entry.created_at = cancel_started_at - 15_000;
    cancel_entry.started_at = Some(cancel_started_at);
    let abort_runner = Arc::clone(&cancel_harness.runner);
    let abort_entry = cancel_entry.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        abort_runner.abort_run(&abort_entry);
    });

    let cancel_outcome = cancel_harness
        .runner
        .run_prompt(cancel_entry, cancel_harness.context())
        .await
        .expect("run cancelled prompt");
    assert!(!cancel_outcome.ok);

    let error_event = cancel_harness
        .events_of("error")
        .into_iter()
        .next()
        .expect("error event");
    assert_eq!(error_event["clientMessageId"], json!("cm-timed-cancel"));
    assert_eq!(error_event["aborted"], json!(true));
    assert_eq!(error_event["outcome"], json!("stopped"));
    assert_eq!(error_event["startedAt"], json!(cancel_started_at));
    let cancel_completed_at = error_event["completedAt"]
        .as_i64()
        .expect("error completedAt");
    assert_eq!(error_event["ts"].as_i64(), Some(cancel_completed_at));
    assert_eq!(
        error_event["elapsedMs"].as_i64(),
        Some(cancel_completed_at - cancel_started_at)
    );

    let cancel_history = cancel_harness.history();
    let cancel_user = cancel_history
        .iter()
        .find(|item| {
            item.role == "user"
                && ads_state::history_client_message_id(item.kind.as_deref()) == "cm-timed-cancel"
        })
        .expect("persisted cancelled user entry");
    let cancel_meta = ads_state::parse_prompt_execution_metadata(cancel_user.kind.as_deref());
    assert_eq!(cancel_meta.turn_started_at, Some(cancel_started_at));
    assert_eq!(cancel_meta.turn_completed_at, Some(cancel_completed_at));
    assert_eq!(cancel_meta.turn_outcome.as_deref(), Some("stopped"));
    cancel_harness.drain().await;
}

#[tokio::test]
async fn preserves_intermediate_assistant_prose_around_subagent_and_on_mid_turn_failure() {
    let calls = Arc::new(Mutex::new(0usize));
    let calls_ref = Arc::clone(&calls);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_ref = Arc::clone(&requests);
    let router = Router::new().route(
        "/v1/responses",
        post(move |body: String| {
            let calls = Arc::clone(&calls_ref);
            let requests = Arc::clone(&requests_ref);
            async move {
                let payload: Value =
                    serde_json::from_str(&body).expect("responses request body");
                requests.lock().expect("requests").push(payload);
                let round = {
                    let mut guard = calls.lock().expect("calls");
                    *guard += 1;
                    *guard
                };
                let events: Vec<Value> = match round {
                    // Turn 1 round 0: visible assistant message + invoke_subagent call
                    1 => {
                        let args = json!({
                            "prompt": "Read hello.txt",
                            "role": "reviewer",
                            "title": "Review hello.txt",
                            "read_only": true
                        })
                        .to_string();
                        vec![
                            json!({"type": "response.created", "response": {"id": "resp-1", "status": "in_progress"}}),
                            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg-1", "role": "assistant", "status": "in_progress", "content": []}}),
                            json!({"type": "response.content_part.added", "item_id": "msg-1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
                            json!({"type": "response.output_text.delta", "item_id": "msg-1", "output_index": 0, "content_index": 0, "delta": "Launching isolated review."}),
                            json!({"type": "response.content_part.done", "item_id": "msg-1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "Launching isolated review.", "annotations": []}}),
                            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg-1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Launching isolated review.", "annotations": []}]}}),
                            json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc-1", "call_id": "call-sub-803", "name": "invoke_subagent", "arguments": args, "status": "completed"}}),
                            json!({"type": "response.completed", "response": {"id": "resp-1", "status": "completed", "output": [
                                {"type": "message", "id": "msg-1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Launching isolated review.", "annotations": []}]},
                                {"type": "function_call", "id": "fc-1", "call_id": "call-sub-803", "name": "invoke_subagent", "arguments": args, "status": "completed"}
                            ]}}),
                        ]
                    }
                    // Subagent child completion
                    2 => vec![
                        json!({"type": "response.created", "response": {"id": "resp-sub", "status": "in_progress"}}),
                        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg-sub", "role": "assistant", "status": "in_progress", "content": []}}),
                        json!({"type": "response.content_part.added", "item_id": "msg-sub", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
                        json!({"type": "response.output_text.delta", "item_id": "msg-sub", "output_index": 0, "content_index": 0, "delta": "hello.txt looks fine."}),
                        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg-sub", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello.txt looks fine.", "annotations": []}]}}),
                        json!({"type": "response.completed", "response": {"id": "resp-sub", "status": "completed", "output": [
                            {"type": "message", "id": "msg-sub", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello.txt looks fine.", "annotations": []}]}
                        ]}}),
                    ],
                    // Turn 1 round 1: final summary
                    3 => vec![
                        json!({"type": "response.created", "response": {"id": "resp-2", "status": "in_progress"}}),
                        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg-2", "role": "assistant", "status": "in_progress", "content": []}}),
                        json!({"type": "response.content_part.added", "item_id": "msg-2", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
                        json!({"type": "response.output_text.delta", "item_id": "msg-2", "output_index": 0, "content_index": 0, "delta": "All checks passed."}),
                        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg-2", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "All checks passed.", "annotations": []}]}}),
                        json!({"type": "response.completed", "response": {"id": "resp-2", "status": "completed", "output": [
                            {"type": "message", "id": "msg-2", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "All checks passed.", "annotations": []}]}
                        ]}}),
                    ],
                    // Turn 2 round 0: visible intermediate prose + read_file tool call
                    4 => {
                        let args = json!({ "file": "hello.txt" }).to_string();
                        vec![
                            json!({"type": "response.created", "response": {"id": "resp-3", "status": "in_progress"}}),
                            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg-3", "role": "assistant", "status": "in_progress", "content": []}}),
                            json!({"type": "response.content_part.added", "item_id": "msg-3", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
                            json!({"type": "response.output_text.delta", "item_id": "msg-3", "output_index": 0, "content_index": 0, "delta": "Before failure prose."}),
                            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg-3", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Before failure prose.", "annotations": []}]}}),
                            json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc-3", "call_id": "call-read-803", "name": "read_file", "arguments": args, "status": "completed"}}),
                            json!({"type": "response.completed", "response": {"id": "resp-3", "status": "completed", "output": [
                                {"type": "message", "id": "msg-3", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Before failure prose.", "annotations": []}]},
                                {"type": "function_call", "id": "fc-3", "call_id": "call-read-803", "name": "read_file", "arguments": args, "status": "completed"}
                            ]}}),
                        ]
                    }
                    // Turn 2 round 1: non-retryable upstream 400 failure after partial work
                    _ => {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(json!({ "error": { "message": "quota exceeded" } })),
                        )
                            .into_response();
                    }
                };
                let body = events
                    .into_iter()
                    .map(|value| format!("data: {value}\n\n"))
                    .collect::<String>();
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    );

    let harness = Harness::start_with_wire(router, "responses", requests).await;
    std::fs::write(harness.workspace.join("hello.txt"), "hello 803\n").expect("write hello.txt");

    // Turn 1: multi-phase turn with intermediate prose before invoke_subagent
    let entry1 = harness.enqueue("cm-native-803-ok", "Review hello.txt");
    let outcome1 = harness
        .runner
        .run_prompt(entry1, harness.context())
        .await
        .expect("run turn 1");
    assert!(outcome1.ok);

    let result1 = harness
        .events_of("result")
        .into_iter()
        .last()
        .expect("result event");
    assert_eq!(
        result1["output"],
        json!("Launching isolated review.\n\nAll checks passed.")
    );
    let items1 = result1["assistantItems"]
        .as_array()
        .expect("assistantItems");
    assert_eq!(items1.len(), 2);
    assert_eq!(items1[0]["text"], json!("Launching isolated review."));
    assert_eq!(items1[1]["text"], json!("All checks passed."));

    let history1 = harness.history();
    let ai1: Vec<(&str, bool)> = history1
        .iter()
        .filter(|e| e.role == "ai")
        .map(|e| {
            (
                e.text.as_str(),
                ads_state::is_intermediate_assistant_history_kind(e.kind.as_deref()),
            )
        })
        .collect();
    assert_eq!(
        ai1,
        vec![
            ("Launching isolated review.", true),
            ("All checks passed.", false),
        ]
    );

    // Turn 2: mid-turn failure preserves intermediate prose emitted before tool call
    let entry2 = harness.enqueue("cm-native-803-fail", "Read and fail");
    let outcome2 = harness
        .runner
        .run_prompt(entry2, harness.context())
        .await
        .expect("run turn 2");
    assert!(!outcome2.ok);

    let history2 = harness.history();
    let tail_start = history2
        .iter()
        .position(|e| {
            e.role == "user"
                && ads_state::history_client_message_id(e.kind.as_deref()) == "cm-native-803-fail"
        })
        .expect("turn 2 user row");
    let turn2_rows = &history2[tail_start..];
    assert!(
        turn2_rows.iter().any(|e| {
            e.role == "ai"
                && e.text == "Before failure prose."
                && ads_state::is_intermediate_assistant_history_kind(e.kind.as_deref())
        }),
        "expected intermediate prose to survive mid-turn failure in HistoryStore: {turn2_rows:?}"
    );
    assert!(
        turn2_rows
            .iter()
            .any(|e| e.role == "status" && e.kind.as_deref() == Some("error")),
        "expected error entry after preserved intermediate prose"
    );

    // Verify reconcile_lane_turn treats a turn with ONLY an intermediate assistant_phase row
    // (e.g. crashed mid-turn before completion or error) as still incomplete (None), NOT Completed.
    let crashed_entry = harness.enqueue("cm-native-803-crashed", "Crashed mid-turn");
    {
        let conn = harness.db.connect().expect("conn");
        let history = ads_state::HistoryStore::new(
            &crashed_entry.lane_namespace,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                &crashed_entry.history_key,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "Crashed mid-turn".to_string(),
                    ts: 90_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-native-803-crashed",
                        None,
                    )),
                },
            )
            .expect("add user");
        history
            .upsert_assistant_phase(
                &conn,
                &crashed_entry.history_key,
                "cm-native-803-crashed",
                "cm-native-803-crashed-message-0",
                "Mid-turn prose before crash.",
                90_001,
                false,
            )
            .expect("upsert phase");
    }
    let reconciled = harness
        .runner
        .reconcile_before_run(&crashed_entry)
        .await
        .expect("reconcile");
    assert!(
        reconciled.is_none(),
        "intermediate assistant_phase must NOT reconcile crashed native turn as Completed: {reconciled:?}"
    );
    harness.drain().await;
}

#[tokio::test]
async fn native_cross_runtime_handoff_injects_full_and_delta_without_polluting_ui_or_backfill() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start_with_wire(
        chat_stream_router_captured(Arc::clone(&requests)),
        "chat",
        Arc::clone(&requests),
    )
    .await;

    // Seed prior AGY turn + subagent summary in HistoryStore before switching to Native.
    {
        let conn = harness.db.connect().expect("conn");
        let history = HistoryStore::new(
            NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                HISTORY_KEY,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "AGY_INITIAL_TASK".to_string(),
                    ts: 1_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-agy-1",
                        Some(&ads_state::PromptExecutionMetadata {
                            agent_id: Some("agy".to_string()),
                            effective_agent_id: Some("agy".to_string()),
                            turn_outcome: Some("completed".to_string()),
                            ..ads_state::PromptExecutionMetadata::default()
                        }),
                    )),
                },
            )
            .expect("seed agy user");
        history
            .upsert_status_by_kind(
                &conn,
                HISTORY_KEY,
                "subagent:reviewer-939",
                &json!({
                    "role": "PR Clean-Room Reviewer",
                    "title": "Review diff",
                    "status": "pass",
                    "summary": "AGY subagent verified schema migration."
                })
                .to_string(),
                1_500,
            )
            .expect("seed subagent");
        history
            .add(
                &conn,
                HISTORY_KEY,
                ads_contract::ws::HistoryEntry {
                    role: "ai".to_string(),
                    text: "AGY_COMPLETED_STEP_1".to_string(),
                    ts: 2_000,
                    kind: None,
                },
            )
            .expect("seed agy ai");
    }

    // Turn 1 on Native: fresh Native transcript receives FULL handoff from AGY.
    let entry1 = harness.enqueue("cm-native-1", "Continue work in Native");
    let out1 = harness
        .runner
        .run_prompt(entry1, harness.context())
        .await
        .expect("native turn 1");
    assert!(out1.ok);

    let req1 = requests.lock().expect("reqs")[0].clone();
    let req1_last_user = req1["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .expect("last user content");
    assert!(
        req1_last_user.contains("<ads_context_handoff mode=\"full\""),
        "expected full handoff in Native request 1: {req1_last_user}"
    );
    assert!(
        req1_last_user.contains("AGY_INITIAL_TASK"),
        "{req1_last_user}"
    );
    assert!(
        req1_last_user.contains("AGY subagent verified schema migration."),
        "{req1_last_user}"
    );
    assert!(
        req1_last_user.contains("AGY_COMPLETED_STEP_1"),
        "{req1_last_user}"
    );
    assert!(
        req1_last_user.starts_with("Continue work in Native\n\n<ads_context_handoff "),
        "{req1_last_user}"
    );

    // UI history and transcript `entries_json` (used for backfill) must store clean user text only.
    let ui_user = harness
        .history()
        .into_iter()
        .find(|e| {
            e.role == "user"
                && ads_state::history_client_message_id(e.kind.as_deref()) == "cm-native-1"
        })
        .expect("ui user row");
    assert_eq!(ui_user.text, "Continue work in Native");
    let transcript_entries = harness.transcript_entries();
    assert_eq!(
        transcript_entries[0]["message"]["content"],
        json!("Continue work in Native"),
        "native transcript entries_json must stay clean for UI backfill"
    );

    // Turn 2 on Native (consecutive): watermark is current -> ZERO handoff injection.
    let entry2 = harness.enqueue("cm-native-2", "Native follow-up question");
    let out2 = harness
        .runner
        .run_prompt(entry2, harness.context())
        .await
        .expect("native turn 2");
    assert!(out2.ok);
    let req2 = requests.lock().expect("reqs")[1].clone();
    let req2_last_user = req2["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .expect("last user content");
    assert_eq!(
        req2_last_user, "Native follow-up question",
        "consecutive Native turn must not inject handoff"
    );

    // Simulate an intervening Codex turn written to HistoryStore, then return to Native.
    {
        let conn = harness.db.connect().expect("conn");
        let history = HistoryStore::new(
            NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                HISTORY_KEY,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "INTERVENING_CODEX_PROMPT".to_string(),
                    ts: 50_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-codex-mid",
                        Some(&ads_state::PromptExecutionMetadata {
                            agent_id: Some("codex".to_string()),
                            effective_agent_id: Some("codex".to_string()),
                            turn_outcome: Some("completed".to_string()),
                            ..ads_state::PromptExecutionMetadata::default()
                        }),
                    )),
                },
            )
            .expect("seed codex user");
        history
            .add(
                &conn,
                HISTORY_KEY,
                ads_contract::ws::HistoryEntry {
                    role: "ai".to_string(),
                    text: "INTERVENING_CODEX_RESULT".to_string(),
                    ts: 51_000,
                    kind: None,
                },
            )
            .expect("seed codex ai");
    }

    // Turn 3 back on Native: receives DELTA handoff containing ONLY the intervening Codex turn.
    let entry3 = harness.enqueue("cm-native-3", "Resume in Native after Codex");
    let out3 = harness
        .runner
        .run_prompt(entry3, harness.context())
        .await
        .expect("native turn 3");
    assert!(out3.ok);
    let req3 = requests.lock().expect("reqs")[2].clone();
    let req3_last_user = req3["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .expect("last user content");
    assert!(
        req3_last_user.contains("<ads_context_handoff mode=\"delta\""),
        "expected delta handoff on return to Native: {req3_last_user}"
    );
    assert!(
        req3_last_user.contains("INTERVENING_CODEX_PROMPT")
            && req3_last_user.contains("INTERVENING_CODEX_RESULT"),
        "{req3_last_user}"
    );
    assert!(
        !req3_last_user.contains("AGY_INITIAL_TASK"),
        "delta handoff must not repeat earlier already-seen AGY turns: {req3_last_user}"
    );
    assert!(
        req3_last_user.starts_with("Resume in Native after Codex\n\n<ads_context_handoff "),
        "{req3_last_user}"
    );

    harness.drain().await;
}

#[tokio::test]
async fn native_omitted_handoff_writes_sanitized_snapshot_readable_via_read_file_tool() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests_ref = Arc::clone(&requests);
    let calls = Arc::new(Mutex::new(0usize));
    let calls_ref = Arc::clone(&calls);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests_ref);
            let calls = Arc::clone(&calls_ref);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("request json");
                requests.lock().expect("requests").push(payload.clone());
                let round = {
                    let mut guard = calls.lock().expect("calls");
                    *guard += 1;
                    *guard
                };
                if round == 1 {
                    // Extract the snapshot path cited in the handoff envelope and call `read_file` on it!
                    let user_content = payload["messages"]
                        .as_array()
                        .and_then(|msgs| {
                            msgs.iter()
                                .rev()
                                .find(|m| m["role"] == "user")
                                .and_then(|m| m["content"].as_str())
                        })
                        .expect("user content");
                    let marker = "Read ";
                    let start =
                        user_content.find(marker).expect("snapshot note in handoff") + marker.len();
                    let end = user_content[start..]
                        .find(" if earlier details")
                        .expect("snapshot path suffix")
                        + start;
                    let snapshot_path = user_content[start..end].to_string();
                    let args = json!({ "file": snapshot_path }).to_string();
                    let chunks = vec![
                        json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call-read-snap",
                                        "type": "function",
                                        "function": {
                                            "name": "read_file",
                                            "arguments": args
                                        }
                                    }]
                                },
                                "finish_reason": null
                            }]
                        }),
                        json!({
                            "choices": [{
                                "delta": {},
                                "finish_reason": "tool_calls"
                            }]
                        }),
                    ];
                    let mut sse = chunks
                        .into_iter()
                        .map(|chunk| format!("data: {chunk}\n\n"))
                        .collect::<String>();
                    sse.push_str("data: [DONE]\n\n");
                    return ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response();
                }

                let chunks = vec![json!({
                    "choices": [{
                        "delta": { "content": "SNAPSHOT_READ_VERIFIED" },
                        "finish_reason": "stop"
                    }]
                })];
                let mut sse = chunks
                    .into_iter()
                    .map(|chunk| format!("data: {chunk}\n\n"))
                    .collect::<String>();
                sse.push_str("data: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
            }
        }),
    );

    let harness = Harness::start(router).await;
    {
        let conn = harness.db.connect().expect("conn");
        let history = HistoryStore::new(
            NAMESPACE,
            ads_state::DEFAULT_HISTORY_MAX_ENTRIES_PER_SESSION,
            ads_state::DEFAULT_HISTORY_MAX_TEXT_LENGTH,
        );
        history
            .add(
                &conn,
                HISTORY_KEY,
                ads_contract::ws::HistoryEntry {
                    role: "user".to_string(),
                    text: "NATIVE_SNAP_GOAL with sk-proj-secret1234567890abcdef".to_string(),
                    ts: 1_000,
                    kind: Some(ads_state::build_client_message_history_kind(
                        "cm-agy-snap-0",
                        Some(&ads_state::PromptExecutionMetadata {
                            agent_id: Some("agy".to_string()),
                            effective_agent_id: Some("agy".to_string()),
                            turn_outcome: Some("completed".to_string()),
                            ..ads_state::PromptExecutionMetadata::default()
                        }),
                    )),
                },
            )
            .expect("seed goal");
        for idx in 1..=160 {
            history
                .add(
                    &conn,
                    HISTORY_KEY,
                    ads_contract::ws::HistoryEntry {
                        role: "ai".to_string(),
                        text: format!("OMITTED_HISTORY_ENTRY_{idx}: {}", "q".repeat(600)),
                        ts: 1_000 + idx,
                        kind: None,
                    },
                )
                .expect("seed entry");
        }
    }

    let entry = harness.enqueue("cm-native-snap-1", "Check omitted history via snapshot");
    let out = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("native snapshot turn");
    assert!(out.ok, "turn should succeed: {:?}", out.error);

    // Round 2 request must contain the tool result from reading the allow-listed snapshot file!
    {
        let reqs = requests.lock().expect("reqs");
        assert_eq!(reqs.len(), 2, "expected tool round + completion round");
        let tool_msg = reqs[1]["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|m| m["role"] == "tool")
            .and_then(|m| m["content"].as_str())
            .expect("tool result");
        assert!(
            tool_msg.contains("NATIVE_SNAP_GOAL") && tool_msg.contains("[REDACTED_SECRET]"),
            "read_file tool must read sanitized snapshot content: {tool_msg}"
        );
        assert!(
            !tool_msg.contains("sk-proj-secret1234567890abcdef"),
            "snapshot must never leak raw secrets: {tool_msg}"
        );
    }

    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_round_turn_emits_live_usage_and_persists_latest_round_context_not_billing_sum() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_route = Arc::clone(&calls);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = Arc::clone(&calls_for_route);
            async move {
                let idx = calls.fetch_add(1, Ordering::SeqCst);
                let chunks = if idx == 0 {
                    vec![
                        json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call-usage-1",
                                        "type": "function",
                                        "function": {
                                            "name": "read_file",
                                            "arguments": "{\"path\":\"note.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }),
                        json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 12_000,
                                "completion_tokens": 300,
                                "total_tokens": 12_300
                            }
                        }),
                    ]
                } else {
                    vec![
                        json!({
                            "choices": [{
                                "delta": { "content": "Checked note." },
                                "finish_reason": "stop"
                            }]
                        }),
                        json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 18_500,
                                "completion_tokens": 450,
                                "total_tokens": 18_950
                            }
                        }),
                    ]
                };
                let mut sse = chunks
                    .into_iter()
                    .map(|chunk| format!("data: {chunk}\n\n"))
                    .collect::<String>();
                sse.push_str("data: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
            }
        }),
    );

    let harness = Harness::start(router).await;
    fs::write(harness.workspace.join("note.txt"), "hello world\n").expect("write note");
    let entry = harness.enqueue("cm-native-usage-1", "Read note.txt");
    let transcript_id = ads_state::derive_native_transcript_id(
        &entry.auth_user_id,
        entry.user_id,
        &entry.workspace_root,
        &entry.lane_namespace,
    );
    let out = harness
        .runner
        .run_prompt(entry, harness.context())
        .await
        .expect("run multi-round turn");
    assert!(out.ok, "turn should succeed: {:?}", out.error);

    let usage_events = harness.events_of("usage");
    assert_eq!(usage_events.len(), 2, "expected one usage frame per round");
    assert_eq!(usage_events[0]["agentId"], json!("codex"));
    assert_eq!(usage_events[0]["used"], json!(12_300));
    assert_eq!(
        usage_events[0]["size"],
        json!(ads_native::DEFAULT_CONTEXT_WINDOW)
    );
    assert_eq!(usage_events[1]["used"], json!(18_950));
    assert_eq!(
        usage_events[1]["size"],
        json!(ads_native::DEFAULT_CONTEXT_WINDOW)
    );

    let conn = harness.db.connect().expect("conn");
    let wm_key = ads_state::build_native_handoff_watermark_key(HISTORY_KEY, &transcript_id);
    let wm = ads_state::load_context_handoff_watermark(&conn, &wm_key)
        .expect("load wm")
        .expect("watermark saved");
    // Watermark must carry latest round (18_950), NOT cumulative billing input_tokens (30_500).
    assert_eq!(wm.last_context_used, Some(18_950));
    assert_eq!(
        wm.last_context_size,
        Some(ads_native::DEFAULT_CONTEXT_WINDOW)
    );

    let cached = ads_state::load_session_context_usage(&conn, "native", &transcript_id)
        .expect("load session usage")
        .expect("session usage cached");
    assert_eq!(cached.used, Some(18_950));
    assert_eq!(cached.size, Some(ads_native::DEFAULT_CONTEXT_WINDOW));

    let turns = ads_state::NativeTranscriptStore::new(&conn, &[])
        .list_turns(&transcript_id, None, false)
        .expect("list turns");
    let turn_usage = turns
        .last()
        .and_then(|t| t.usage.as_ref())
        .expect("turn usage");
    // Billing totals remain cumulative across rounds while context_used records latest round.
    assert_eq!(turn_usage["input_tokens"], json!(30_500));
    assert_eq!(turn_usage["output_tokens"], json!(750));
    assert_eq!(turn_usage["context_used"], json!(18_950));
    assert_eq!(
        turn_usage["context_size"],
        json!(ads_native::DEFAULT_CONTEXT_WINDOW)
    );

    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_pre_compaction_runs_async_and_applies_on_next_turn_without_mutating_transcript()
{
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests_for_router = Arc::clone(&requests);
    let summary_count_for_router = Arc::clone(&summary_count);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests_for_router);
            let summary_count = Arc::clone(&summary_count_for_router);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let is_summary = payload.get("tools").is_none();
                requests.lock().expect("requests").push(payload);
                if is_summary {
                    let count = summary_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let body = json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": format!("Compact summary gen {count}: preserved earlier architecture decisions.")
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 200, "completion_tokens": 20, "total_tokens": 220}
                    })
                    .to_string();
                    return ([(header::CONTENT_TYPE, "application/json")], body).into_response();
                }
                let reply = format!("Detailed assistant analysis: {}", "r".repeat(6_000));
                let event = json!({
                    "choices": [{"delta": {"content": reply}, "finish_reason": "stop"}]
                });
                let body = format!(
                    "data: {event}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":4000,\"completion_tokens\":1500,\"total_tokens\":5500}}}}\n\ndata: [DONE]\n\n"
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    );

    let harness = Harness::start_with_wire(router, "chat", Arc::clone(&requests)).await;
    harness.set_model_config_json(json!({
        "max_input_tokens": 11_000,
        "max_output_tokens": 1_000
    }));

    // Run 3 large completed turns so total effective context exceeds 65% of 10_000 input budget.
    let e1 = harness.enqueue("cm-bg-1", &format!("TURN_ONE_MARKER {}", "a".repeat(6_000)));
    let transcript_id = transcript_id_for(&e1);
    assert!(
        harness
            .runner
            .run_prompt(e1, harness.context())
            .await
            .expect("turn 1")
            .ok
    );
    let e2 = harness.enqueue("cm-bg-2", &format!("TURN_TWO_MARKER {}", "b".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e2, harness.context())
            .await
            .expect("turn 2")
            .ok
    );
    // Still only 2 turns (keep_recent_turns == 2) -> no background compaction yet.
    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    assert_eq!(summary_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    let e3 = harness.enqueue(
        "cm-bg-3",
        &format!("TURN_THREE_MARKER {}", "c".repeat(6_000)),
    );
    assert!(
        harness
            .runner
            .run_prompt(e3, harness.context())
            .await
            .expect("turn 3")
            .ok
    );
    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    assert_eq!(summary_count.load(std::sync::atomic::Ordering::SeqCst), 1);

    let saved_first = {
        let conn = harness.db.connect().expect("conn");
        NativeTranscriptStore::new(&conn, &[])
            .load_background_compaction(&transcript_id)
            .expect("load compaction")
            .expect("compaction saved after turn 3")
    };
    assert_eq!(saved_first.covered_turn_count, 1);
    assert!(saved_first.summary.contains("Compact summary gen 1"));
    assert!(saved_first.summary_estimated_tokens < saved_first.source_estimated_tokens);

    // Turn 4 consumes the background summary immediately, keeps turns 2 & 3 verbatim,
    // emits a context diagnostic, and leaves durable transcript untouched.
    let e4 = harness.enqueue(
        "cm-bg-4",
        &format!("TURN_FOUR_MARKER {}", "d".repeat(6_000)),
    );
    assert!(
        harness
            .runner
            .run_prompt(e4, harness.context())
            .await
            .expect("turn 4")
            .ok
    );

    let bodies_after_t4 = harness.request_bodies();
    let t4_request = bodies_after_t4
        .iter()
        .rev()
        .find(|body| body.get("tools").is_some())
        .expect("turn 4 model request");
    let t4_messages = t4_request
        .get("messages")
        .and_then(Value::as_array)
        .expect("t4 messages");
    assert!(has_message_text(
        t4_messages,
        ads_native::BACKGROUND_COMPACTION_ASSISTANT_PREFIX
    ));
    assert!(has_message_text(t4_messages, "Compact summary gen 1"));
    assert!(
        !has_message_text(t4_messages, "TURN_ONE_MARKER"),
        "compacted turn 1 raw text should be replaced by summary"
    );
    assert!(has_message_text(t4_messages, "TURN_TWO_MARKER"));
    assert!(has_message_text(t4_messages, "TURN_THREE_MARKER"));
    assert!(has_message_text(t4_messages, "TURN_FOUR_MARKER"));
    assert!(harness.events_of("context").iter().any(|event| {
        event
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.ends_with("-bg-compaction"))
    }));

    // Wait for chained compaction after Turn 4 -> covers turns 1..=2 and includes gen 1 summary.
    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    assert_eq!(summary_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    let saved_second = {
        let conn = harness.db.connect().expect("conn");
        let store = NativeTranscriptStore::new(&conn, &[]);
        let turns = store
            .list_turns(&transcript_id, None, false)
            .expect("durable turns intact");
        assert_eq!(
            turns.len(),
            4,
            "durable transcript turns must remain unmodified"
        );
        assert!(turns[0].messages.to_string().contains("TURN_ONE_MARKER"));
        store
            .load_background_compaction(&transcript_id)
            .expect("load chained compaction")
            .expect("chained compaction saved")
    };
    assert_eq!(saved_second.covered_turn_count, 2);
    assert!(saved_second.summary.contains("Compact summary gen 2"));

    let all_bodies = harness.request_bodies();
    let summary_requests: Vec<&Value> = all_bodies
        .iter()
        .filter(|body| body.get("tools").is_none())
        .collect();
    assert_eq!(summary_requests.len(), 2);
    let second_summary_msgs = summary_requests[1]
        .get("messages")
        .and_then(Value::as_array)
        .expect("second summary messages");
    assert!(has_message_text(
        second_summary_msgs,
        "Compact summary gen 1"
    ));
    assert!(has_message_text(second_summary_msgs, "TURN_TWO_MARKER"));

    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_turn_cancels_inflight_background_compaction_and_blocks_stale_commit() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary_started = Arc::new(tokio::sync::Notify::new());
    let summary_release = Arc::new(tokio::sync::Notify::new());
    let summary_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests_for_router = Arc::clone(&requests);
    let started_for_router = Arc::clone(&summary_started);
    let release_for_router = Arc::clone(&summary_release);
    let calls_for_router = Arc::clone(&summary_calls);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests_for_router);
            let started = Arc::clone(&started_for_router);
            let release = Arc::clone(&release_for_router);
            let calls = Arc::clone(&calls_for_router);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let is_summary = payload.get("tools").is_none();
                requests.lock().expect("requests").push(payload);
                if is_summary {
                    let call_idx = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if call_idx == 1 {
                        started.notify_one();
                        release.notified().await;
                    }
                    let body = json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": format!("Summary attempt {call_idx}")
                            },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    return ([(header::CONTENT_TYPE, "application/json")], body).into_response();
                }
                let reply = format!("Reply {}", "y".repeat(6_000));
                let event = json!({
                    "choices": [{"delta": {"content": reply}, "finish_reason": "stop"}]
                });
                let body = format!("data: {event}\n\ndata: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    );

    let harness = Harness::start_with_wire(router, "chat", Arc::clone(&requests)).await;
    harness.set_model_config_json(json!({
        "max_input_tokens": 11_000,
        "max_output_tokens": 1_000
    }));

    let e1 = harness.enqueue("cm-race-1", &format!("RACE_1 {}", "a".repeat(6_000)));
    let transcript_id = transcript_id_for(&e1);
    assert!(
        harness
            .runner
            .run_prompt(e1, harness.context())
            .await
            .expect("t1")
            .ok
    );
    let e2 = harness.enqueue("cm-race-2", &format!("RACE_2 {}", "b".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e2, harness.context())
            .await
            .expect("t2")
            .ok
    );
    let e3 = harness.enqueue("cm-race-3", &format!("RACE_3 {}", "c".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e3, harness.context())
            .await
            .expect("t3")
            .ok
    );

    // Wait until turn 3's background compaction request hits the mock server.
    tokio::time::timeout(Duration::from_secs(5), summary_started.notified())
        .await
        .expect("background compaction should start after turn 3");

    // Immediately run Turn 4 while Turn 3's summary request is still blocked on the server.
    // Turn 4 must cancel the in-flight compaction and complete without waiting on it.
    let e4 = harness.enqueue("cm-race-4", "short follow-up");
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            harness.runner.run_prompt(e4, harness.context()),
        )
        .await
        .expect("turn 4 must not block on inflight background compaction")
        .expect("turn 4")
        .ok
    );

    // Release the old server handler and await Turn 4's fresh background compaction.
    summary_release.notify_waiters();
    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;

    let saved = {
        let conn = harness.db.connect().expect("conn");
        NativeTranscriptStore::new(&conn, &[])
            .load_background_compaction(&transcript_id)
            .expect("load compaction")
            .expect("fresh compaction from turn 4 should persist")
    };
    // Stale attempt 1 (covered_turn_count=1) must not win over Turn 4's compaction (covered_turn_count=2).
    assert_eq!(saved.covered_turn_count, 2);
    assert!(saved.summary.contains("Summary attempt 2"));

    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_background_compaction_does_not_fail_turn_or_corrupt_continuation() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests_for_router = Arc::clone(&requests);
    let failures_for_router = Arc::clone(&summary_failures);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let requests = Arc::clone(&requests_for_router);
            let failures = Arc::clone(&failures_for_router);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("chat request body");
                let is_summary = payload.get("tools").is_none();
                requests.lock().expect("requests").push(payload);
                if is_summary {
                    failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "temporary summary error",
                    )
                        .into_response();
                }
                let reply = format!("Normal reply {}", "m".repeat(6_000));
                let event = json!({
                    "choices": [{"delta": {"content": reply}, "finish_reason": "stop"}]
                });
                let body = format!("data: {event}\n\ndata: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
            }
        }),
    );

    let harness = Harness::start_with_wire(router, "chat", Arc::clone(&requests)).await;
    harness.set_model_config_json(json!({
        "max_input_tokens": 11_000,
        "max_output_tokens": 1_000
    }));

    let e1 = harness.enqueue("cm-fail-bg-1", &format!("FAIL_BG_1 {}", "a".repeat(6_000)));
    let transcript_id = transcript_id_for(&e1);
    assert!(
        harness
            .runner
            .run_prompt(e1, harness.context())
            .await
            .expect("t1")
            .ok
    );
    let e2 = harness.enqueue("cm-fail-bg-2", &format!("FAIL_BG_2 {}", "b".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e2, harness.context())
            .await
            .expect("t2")
            .ok
    );
    let e3 = harness.enqueue("cm-fail-bg-3", &format!("FAIL_BG_3 {}", "c".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e3, harness.context())
            .await
            .expect("t3")
            .ok
    );

    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    assert_eq!(
        summary_failures.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "background compaction should attempt once without noisy retries"
    );
    {
        let conn = harness.db.connect().expect("conn");
        assert!(
            NativeTranscriptStore::new(&conn, &[])
                .load_background_compaction(&transcript_id)
                .expect("load compaction")
                .is_none()
        );
    }

    // Subsequent turn still succeeds seamlessly with full durable transcript continuation.
    let e4 = harness.enqueue("cm-fail-bg-4", "follow up after failed compaction");
    assert!(
        harness
            .runner
            .run_prompt(e4, harness.context())
            .await
            .expect("t4")
            .ok
    );
    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    harness.drain().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_pre_compaction_works_on_responses_api_with_trailing_user_and_stripped_sidecars()
{
    let requests = Arc::new(Mutex::new(Vec::new()));
    let summary_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests_for_router = Arc::clone(&requests);
    let summary_count_for_router = Arc::clone(&summary_count);
    let router = Router::new().route(
        "/v1/responses",
        post(move |body: String| {
            let requests = Arc::clone(&requests_for_router);
            let summary_count = Arc::clone(&summary_count_for_router);
            async move {
                let payload: Value = serde_json::from_str(&body).expect("responses request body");
                let is_summary = payload
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_none_or(|tools| tools.is_empty());
                requests.lock().expect("requests").push(payload);
                if is_summary {
                    summary_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let response = json!({
                        "id": "resp-summary-1",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "id": "msg-summary-1",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": "Responses API concise summary of turn 1."}]
                        }],
                        "usage": {"input_tokens": 120, "output_tokens": 16, "total_tokens": 136}
                    });
                    return (
                        [(header::CONTENT_TYPE, "application/json")],
                        response.to_string(),
                    )
                        .into_response();
                }
                let reply = format!("Responses reply {}", "w".repeat(6_000));
                let completed = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp-turn",
                        "status": "completed",
                        "output": [
                            {"type": "reasoning", "id": "rs-turn", "encrypted_content": "opaque-reasoning-blob", "summary": []},
                            {
                                "type": "message",
                                "id": "msg-turn",
                                "role": "assistant",
                                "status": "completed",
                                "phase": "final_answer",
                                "content": [{"type": "output_text", "text": reply}]
                            }
                        ],
                        "usage": {"input_tokens": 4_000, "output_tokens": 1_500, "total_tokens": 5_500}
                    }
                });
                let sse = format!(
                    "data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg-turn\",\"output_index\":1,\"content_index\":0,\"delta\":{}}}\n\ndata: {completed}\n\n",
                    serde_json::to_string(&reply).expect("json reply")
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
            }
        }),
    );

    let harness = Harness::start_with_wire(router, "responses", Arc::clone(&requests)).await;
    harness.set_model_config_json(json!({
        "max_input_tokens": 11_000,
        "max_output_tokens": 1_000
    }));

    let e1 = harness.enqueue("cm-resp-1", &format!("RESP_TURN_1 {}", "a".repeat(6_000)));
    let transcript_id = transcript_id_for(&e1);
    assert!(
        harness
            .runner
            .run_prompt(e1, harness.context())
            .await
            .expect("t1")
            .ok
    );
    let e2 = harness.enqueue("cm-resp-2", &format!("RESP_TURN_2 {}", "b".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e2, harness.context())
            .await
            .expect("t2")
            .ok
    );
    let e3 = harness.enqueue("cm-resp-3", &format!("RESP_TURN_3 {}", "c".repeat(6_000)));
    assert!(
        harness
            .runner
            .run_prompt(e3, harness.context())
            .await
            .expect("t3")
            .ok
    );

    harness
        .runner
        .wait_for_background_compaction(&transcript_id)
        .await;
    assert_eq!(summary_count.load(std::sync::atomic::Ordering::SeqCst), 1);

    let all_bodies = harness.request_bodies();
    let summary_body = all_bodies
        .iter()
        .find(|body| {
            body.get("tools")
                .and_then(Value::as_array)
                .is_none_or(|tools| tools.is_empty())
        })
        .expect("responses summary request");
    let input_items = summary_body
        .get("input")
        .and_then(Value::as_array)
        .expect("responses input items");
    assert!(
        !input_items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("reasoning")),
        "responses summary input must not replay encrypted reasoning sidecars"
    );
    let last_item = input_items.last().expect("trailing input item");
    assert_eq!(last_item.get("role").and_then(Value::as_str), Some("user"));
    assert!(
        last_item
            .to_string()
            .contains(ads_native::BACKGROUND_SUMMARY_USER_PROMPT),
        "responses summary input must end with explicit user summary prompt"
    );

    // Turn 4 consumes the saved summary cleanly over Responses API.
    let e4 = harness.enqueue("cm-resp-4", "follow up on responses");
    assert!(
        harness
            .runner
            .run_prompt(e4, harness.context())
            .await
            .expect("t4")
            .ok
    );
    let latest_turn_body = harness
        .request_bodies()
        .into_iter()
        .rev()
        .find(|body| {
            body.get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
        })
        .expect("turn 4 responses request");
    let latest_input = latest_turn_body["input"].to_string();
    assert!(latest_input.contains("Responses API concise summary of turn 1."));
    assert!(!latest_input.contains("RESP_TURN_1"));

    harness.drain().await;
}
