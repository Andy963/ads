use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ads_auth::{AuthConfig, AuthService};
use ads_http::{CookieSecureMode, RouterConfig, build_router};
use ads_state::{StateDb, WorkspaceDb};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

struct TestApp {
    _dir: TempDir,
    db: StateDb,
    router: Router,
}

fn test_app() -> TestApp {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let workspace_db = Arc::new(WorkspaceDb::open(dir.path().join("workspace.db")).expect("ws db"));
    let auth = Arc::new(AuthService::new(
        db.clone(),
        AuthConfig {
            session_pepper: "test-voice-pepper".to_string(),
            ..AuthConfig::default()
        },
    ));
    auth.init_admin("admin", "secret").expect("init admin");
    let router = build_router(
        auth,
        RouterConfig::new(
            CookieSecureMode::Never,
            vec![dir.path().to_path_buf()],
            HashSet::new(),
            workspace_db,
            dir.path().to_path_buf(),
        ),
    );
    TestApp {
        _dir: dir,
        db,
        router,
    }
}

async fn login(router: &Router) -> String {
    let request = Request::builder()
        .method("POST")
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "username": "admin", "password": "secret" }).to_string(),
        ))
        .expect("login request");
    let response = router.clone().oneshot(request).await.expect("login resp");
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get(header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .expect("cookie str")
        .split(';')
        .next()
        .expect("cookie kv")
        .to_string()
}

async fn send_json(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value, Option<HeaderValue>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let cache_control = response.headers().get(header::CACHE_CONTROL).cloned();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, parsed, cache_control)
}

async fn send_audio(
    router: &Router,
    cookie: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> (StatusCode, Value, Option<HeaderValue>) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/audio/transcriptions")
        .header(header::CONTENT_TYPE, content_type);
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::from(bytes)).expect("audio req"))
        .await
        .expect("audio resp");
    let status = response.status();
    let cache_control = response.headers().get(header::CACHE_CONTROL).cloned();
    let payload = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let parsed = serde_json::from_slice(&payload)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&payload) }));
    (status, parsed, cache_control)
}

#[allow(clippy::too_many_arguments)]
async fn setup_provider_and_model(
    router: &Router,
    cookie: &str,
    name: &str,
    base_url: &str,
    api_key: &str,
    wire_api: &str,
    model_id: &str,
    service: &str,
) -> (String, String) {
    let (status, provider, _) = send_json(
        router,
        "POST",
        "/api/model-providers",
        cookie,
        Some(json!({
            "name": name,
            "baseUrl": base_url,
            "apiKey": api_key,
            "wireApi": wire_api,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let provider_id = provider["id"].as_str().expect("provider id").to_string();

    let (status, model, _) = send_json(
        router,
        "POST",
        "/api/model-configs",
        cookie,
        Some(json!({
            "modelId": model_id,
            "displayName": model_id,
            "provider": name,
            "providerId": provider_id,
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{model}");
    let config_id = model["id"].as_str().expect("model id").to_string();

    let (status, _, _) = send_json(
        router,
        "PUT",
        &format!("/api/model-services/{service}"),
        cookie,
        Some(json!({ "modelIds": [config_id], "defaultModelId": config_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    (provider_id, config_id)
}

#[tokio::test]
async fn voice_routes_require_authentication_and_set_no_store() {
    let app = test_app();

    let (status, _, _) = send_json(&app.router, "GET", "/api/voice/settings", "", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        "",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/correction",
        "",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unauthenticated oversized audio upload must still return 401 before body size rejection.
    let (status, _, _) = send_audio(&app.router, "", "audio/webm", vec![1u8; 64]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = login(&app.router).await;
    let (status, body, cache_control) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        cache_control.as_ref().and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(body["source"], json!("defaults"));
    assert_eq!(body["configured"], json!(false));
    assert_eq!(body["hasApiKey"], json!(false));
    assert_eq!(body["correctionHasApiKey"], json!(false));
    assert_eq!(body["config"]["enabled"], json!(true));
    assert_eq!(
        body["config"]["transcription"]["provider"],
        json!("unconfigured")
    );
    assert_eq!(body["config"]["transcription"]["language"], json!("zh"));
    assert_eq!(body["config"]["transcription"]["timeoutMs"], json!(120_000));
    assert_eq!(body["config"]["correction"]["enabled"], json!(false));
    assert_eq!(
        body["config"]["correction"]["reasoningEffort"],
        json!("high")
    );
    assert_eq!(body["config"]["totalTimeoutMs"], json!(135_000));
    assert!(body.get("recoveryRequired").is_none());
}

#[tokio::test]
async fn voice_and_correction_settings_persist_independently_and_recover_corrupt_state() {
    let app = test_app();
    let cookie = login(&app.router).await;

    let (asr_provider_id, _) = setup_provider_and_model(
        &app.router,
        &cookie,
        "Groq",
        "https://api.groq.com/openai/v1",
        "groq-secret",
        "chat",
        "whisper-large-v3",
        "transcription",
    )
    .await;
    let (corr_provider_id, _) = setup_provider_and_model(
        &app.router,
        &cookie,
        "OpenAI",
        "https://api.openai.com/v1",
        "openai-secret",
        "responses",
        "gpt-4.1-mini",
        "correction",
    )
    .await;

    // GET reflects hydrated service providers and credentials.
    let (status, loaded, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{loaded}");
    assert_eq!(loaded["configured"], json!(true));
    assert_eq!(loaded["hasApiKey"], json!(true));
    assert_eq!(loaded["correctionHasApiKey"], json!(true));
    assert_eq!(
        loaded["config"]["transcription"]["providerId"],
        json!(asr_provider_id)
    );
    assert_eq!(
        loaded["config"]["transcription"]["model"],
        json!("whisper-large-v3")
    );
    assert_eq!(
        loaded["config"]["correction"]["providerId"],
        json!(corr_provider_id)
    );
    assert_eq!(
        loaded["config"]["correction"]["model"],
        json!("gpt-4.1-mini")
    );

    // Save transcription options via PUT /api/voice/settings.
    let mut transcription_cfg = loaded["config"]["transcription"].clone();
    transcription_cfg["language"] = json!("en-US");
    transcription_cfg["prompt"] = json!("Technical terms: ADS, Axum");
    transcription_cfg["timeoutMs"] = json!(45_000);
    let (status, saved_asr, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "transcription": transcription_cfg,
                "totalTimeoutMs": 60_000
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved_asr}");
    assert_eq!(saved_asr["source"], json!("saved"));
    assert_eq!(
        saved_asr["config"]["transcription"]["language"],
        json!("en-US")
    );
    assert_eq!(
        saved_asr["config"]["transcription"]["prompt"],
        json!("Technical terms: ADS, Axum")
    );
    assert_eq!(saved_asr["config"]["totalTimeoutMs"], json!(60_000));
    assert_eq!(saved_asr["config"]["correction"]["enabled"], json!(false));

    // Save correction options independently via PUT /api/voice/correction without touching transcription.
    let mut correction_cfg = saved_asr["config"]["correction"].clone();
    correction_cfg["enabled"] = json!(true);
    correction_cfg["systemPrompt"] = json!("Fix punctuation only.");
    correction_cfg["reasoningEffort"] = json!("medium");
    correction_cfg["timeoutMs"] = json!(12_000);
    let (status, saved_corr, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/correction",
        &cookie,
        Some(json!({ "config": correction_cfg })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved_corr}");
    assert_eq!(saved_corr["config"]["correction"]["enabled"], json!(true));
    assert_eq!(
        saved_corr["config"]["correction"]["systemPrompt"],
        json!("Fix punctuation only.")
    );
    assert_eq!(
        saved_corr["config"]["correction"]["reasoningEffort"],
        json!("medium")
    );
    assert_eq!(
        saved_corr["config"]["correction"]["timeoutMs"],
        json!(12_000)
    );
    // Transcription options remain intact.
    assert_eq!(
        saved_corr["config"]["transcription"]["language"],
        json!("en-US")
    );
    assert_eq!(saved_corr["config"]["totalTimeoutMs"], json!(60_000));

    // Validation rejects invalid language / blank systemPrompt / out-of-range timeout / unknown fields.
    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/correction",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "provider": "OpenAI",
                "providerId": corr_provider_id,
                "baseUrl": "https://api.openai.com/v1",
                "model": "gpt-4.1-mini",
                "systemPrompt": "   ",
                "reasoningEffort": "high",
                "timeoutMs": 15_000
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "transcription": {
                    "provider": "Groq",
                    "providerId": asr_provider_id,
                    "baseUrl": "https://api.groq.com/openai/v1",
                    "model": "whisper-large-v3",
                    "language": "INVALID_LANG",
                    "prompt": "",
                    "timeoutMs": 500
                },
                "totalTimeoutMs": 60_000
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Corrupt stored kv_state triggers `recoveryRequired: true`, rejects non-reset save, and recovers on `resetOptions: true`.
    {
        let conn = app.db.connect().expect("conn");
        conn.execute(
            "UPDATE kv_state SET value = '{corrupt' WHERE namespace = 'voice_settings'",
            [],
        )
        .expect("corrupt voice_settings");
    }
    let (status, corrupt, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{corrupt}");
    assert_eq!(corrupt["recoveryRequired"], json!(true));
    assert_eq!(corrupt["configured"], json!(false));

    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "transcription": corrupt["config"]["transcription"],
                "totalTimeoutMs": 135_000
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, recovered, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "transcription": corrupt["config"]["transcription"],
                "totalTimeoutMs": 135_000
            },
            "resetOptions": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert!(recovered.get("recoveryRequired").is_none());
    assert_eq!(recovered["configured"], json!(true));
    assert_eq!(recovered["source"], json!("saved"));
}

#[tokio::test]
async fn audio_transcriptions_runs_asr_and_correction_with_fallbacks_and_validation() {
    let app = test_app();
    let cookie = login(&app.router).await;

    // Input validation before configuration lookup: empty body -> 400, bad MIME -> 415.
    let (status, _, _) = send_audio(&app.router, &cookie, "audio/webm", Vec::new()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = send_audio(&app.router, &cookie, "text/plain", b"hello".to_vec()).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Unconfigured voice service returns 409 Conflict.
    let (status, unconfigured, _) = send_audio(
        &app.router,
        &cookie,
        "audio/webm;codecs=opus",
        b"fake-audio".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{unconfigured}");

    // Start mock upstream server handling both `/v1/audio/transcriptions` and `/v1/chat/completions`.
    let corr_mode = Arc::new(AtomicUsize::new(0)); // 0=ok, 1=500 error, 2=slow timeout
    let asr_mode = Arc::new(AtomicUsize::new(0)); // 0=ok, 1=401 auth fail, 2=slow timeout, 3=oversized response
    let corr_mode_ref = Arc::clone(&corr_mode);
    let asr_mode_ref = Arc::clone(&asr_mode);

    let upstream = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let mode = asr_mode_ref.load(Ordering::SeqCst);
                async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer asr-test-key");
                    let body_text = String::from_utf8_lossy(&body);
                    assert!(body_text.contains("name=\"file\"; filename=\"recording.webm\""));
                    assert!(body_text.contains("whisper-large-v3"));
                    match mode {
                        1 => (StatusCode::UNAUTHORIZED, json!({ "error": "bad key" }).to_string()),
                        2 => {
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                            (StatusCode::OK, json!({ "text": "too late" }).to_string())
                        }
                        3 => (StatusCode::OK, "a".repeat(300 * 1024)),
                        _ => (
                            StatusCode::OK,
                            json!({ "text": "  hello wrld  " }).to_string(),
                        ),
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap| {
                let mode = corr_mode_ref.load(Ordering::SeqCst);
                async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(auth, "Bearer corr-test-key");
                    match mode {
                        1 => (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "boom" }).to_string()),
                        2 => {
                            tokio::time::sleep(Duration::from_millis(1500)).await;
                            (
                                StatusCode::OK,
                                json!({
                                    "choices": [{ "message": { "role": "assistant", "content": "too late" }, "finish_reason": "stop" }]
                                })
                                .to_string(),
                            )
                        }
                        _ => (
                            StatusCode::OK,
                            json!({
                                "choices": [{ "message": { "role": "assistant", "content": "Hello, world." }, "finish_reason": "stop" }],
                                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                            })
                            .to_string(),
                        ),
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, upstream).await;
    });
    let base_url = format!("http://{addr}/v1");

    setup_provider_and_model(
        &app.router,
        &cookie,
        "MockASR",
        &base_url,
        "asr-test-key",
        "chat",
        "whisper-large-v3",
        "transcription",
    )
    .await;
    setup_provider_and_model(
        &app.router,
        &cookie,
        "MockCorr",
        &base_url,
        "corr-test-key",
        "chat",
        "gpt-correct",
        "correction",
    )
    .await;

    // 1. Transcription only (correction disabled by default).
    let (status, resp, cache_control) = send_audio(
        &app.router,
        &cookie,
        "audio/webm;codecs=opus",
        b"fake-audio".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(
        cache_control.as_ref().and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(resp["ok"], json!(true));
    assert_eq!(resp["text"], json!("hello wrld"));
    assert_eq!(resp["provider"], json!("MockASR"));
    assert_eq!(resp["corrected"], json!(false));
    assert_eq!(resp["correction"]["status"], json!("disabled"));

    // 2. Enable correction with 1000ms timeout and run ASR + correction success.
    let (_, current, _) = send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    let mut corr_cfg = current["config"]["correction"].clone();
    corr_cfg["enabled"] = json!(true);
    corr_cfg["timeoutMs"] = json!(1_000);
    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/correction",
        &cookie,
        Some(json!({ "config": corr_cfg })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["ok"], json!(true));
    assert_eq!(resp["text"], json!("Hello, world."));
    assert_eq!(resp["corrected"], json!(true));
    assert_eq!(resp["correction"]["status"], json!("completed"));

    // 3. Correction failure retains raw transcript and reports failed warning.
    corr_mode.store(1, Ordering::SeqCst);
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["ok"], json!(true));
    assert_eq!(resp["text"], json!("hello wrld"));
    assert_eq!(resp["corrected"], json!(false));
    assert_eq!(resp["correction"]["status"], json!("failed"));
    assert!(
        resp["correction"]["warning"]
            .as_str()
            .is_some_and(|w| !w.is_empty())
    );

    // 4. Correction timeout retains raw transcript and reports timeout warning.
    corr_mode.store(2, Ordering::SeqCst);
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["text"], json!("hello wrld"));
    assert_eq!(resp["correction"]["status"], json!("failed"));
    assert!(
        resp["correction"]["warning"]
            .as_str()
            .is_some_and(|w| w.contains("超时"))
    );

    // 5. ASR upstream auth failure -> 502; oversized response -> 502; ASR timeout -> 504;
    //    oversized upload (>25 MiB) -> 413 (authenticated) / 401 (unauthenticated).
    let oversized = vec![0u8; 25 * 1024 * 1024 + 1];
    let (status, _, _) = send_audio(&app.router, "", "audio/webm", oversized.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send_audio(&app.router, &cookie, "audio/webm", oversized).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    asr_mode.store(1, Ordering::SeqCst);
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{resp}");

    asr_mode.store(3, Ordering::SeqCst);
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{resp}");

    let mut asr_cfg = current["config"]["transcription"].clone();
    asr_cfg["timeoutMs"] = json!(1_000);
    let (status, _, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": true,
                "transcription": asr_cfg,
                "totalTimeoutMs": 2_000
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    asr_mode.store(2, Ordering::SeqCst);
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{resp}");

    server.abort();
}

#[tokio::test]
async fn voice_migrates_legacy_v1_record_and_rejects_upstream_redirects() {
    let app = test_app();
    let cookie = login(&app.router).await;

    // Seed a legacy pre-correction v1 `voice_settings` row referencing a conversation model ID.
    let (_, me, _) = send_json(&app.router, "GET", "/api/auth/me", &cookie, None).await;
    let owner_id = me["id"].as_str().expect("owner id").to_string();
    let legacy_profile = uuid::Uuid::new_v4().to_string();
    {
        let conn = app.db.connect().expect("conn");
        let cred_store = ads_state::UpstreamCredentialStore::for_state_db(app.db.path());
        cred_store
            .save(
                &conn,
                &owner_id,
                &ads_state::UpstreamCredentials {
                    base_url: "https://api.groq.com/openai/v1".to_string(),
                    provider: "groq".to_string(),
                    api_key: "legacy-groq-key".to_string(),
                },
                Some(&legacy_profile),
            )
            .expect("save legacy cred");
        let legacy_json = json!({
            "config": {
                "enabled": true,
                "transcription": {
                    "provider": "groq",
                    "baseUrl": "https://api.groq.com/openai/v1/",
                    "model": "whisper-large-v3",
                    "language": "zh",
                    "prompt": "legacy prompt",
                    "timeoutMs": 90_000
                },
                "correction": {
                    "enabled": true,
                    "modelConfigId": "some-conversation-model-id",
                    "timeoutMs": 10_000
                },
                "totalTimeoutMs": 100_000
            },
            "credentialProfile": legacy_profile
        });
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at)
             VALUES ('voice_settings', ?1, ?2, 1)",
            rusqlite::params![owner_id, legacy_json.to_string()],
        )
        .expect("insert legacy voice_settings");
    }

    // GET /api/voice/settings migrates v1 -> v2, imports transcription provider/model,
    // and never copies conversation secrets into correction (ADR 0032).
    let (status, migrated, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{migrated}");
    assert_eq!(migrated["source"], json!("saved"));
    assert_eq!(migrated["configured"], json!(true));
    assert_eq!(migrated["hasApiKey"], json!(true));
    assert_eq!(migrated["correctionHasApiKey"], json!(false));
    assert_eq!(
        migrated["config"]["transcription"]["model"],
        json!("whisper-large-v3")
    );
    assert_eq!(
        migrated["config"]["transcription"]["prompt"],
        json!("legacy prompt")
    );
    assert_eq!(
        migrated["config"]["correction"]["provider"],
        json!("unconfigured")
    );
    assert_eq!(migrated["config"]["correction"]["model"], json!(""));

    // Verify stored row was upgraded to version 2.
    {
        let conn = app.db.connect().expect("conn");
        let raw: String = conn
            .query_row(
                "SELECT value FROM kv_state WHERE namespace = 'voice_settings' AND key = ?1",
                rusqlite::params![owner_id],
                |row| row.get(0),
            )
            .expect("v2 row");
        let stored: Value = serde_json::from_str(&raw).expect("v2 json");
        assert_eq!(stored["version"], json!(2));
    }

    // Verify ASR upstream 302 redirect is never followed (returns 502 Bad Gateway).
    let redirect_upstream = Router::new().route(
        "/v1/audio/transcriptions",
        post(|| async {
            (
                StatusCode::FOUND,
                [(header::LOCATION, "https://attacker.invalid/steal")],
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, redirect_upstream).await;
    });
    setup_provider_and_model(
        &app.router,
        &cookie,
        "RedirectASR",
        &format!("http://{addr}/v1"),
        "secret-not-leaked",
        "chat",
        "whisper-1",
        "transcription",
    )
    .await;
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/wav", b"RIFF....WAVE".to_vec()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{resp}");
    server.abort();
}

#[tokio::test]
async fn voice_concurrent_stage_saves_unsupported_wire_api_and_invalid_urls_fail_closed() {
    let app = test_app();
    let cookie = login(&app.router).await;

    let chat_hits = Arc::new(AtomicUsize::new(0));
    let chat_hits_ref = Arc::clone(&chat_hits);
    let upstream = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(|| async { (StatusCode::OK, json!({ "text": "raw transcript" }).to_string()) }),
        )
        .route(
            "/v1/chat/completions",
            post(move || {
                let hits = Arc::clone(&chat_hits_ref);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        json!({
                            "choices": [{ "message": { "role": "assistant", "content": "should not run" }, "finish_reason": "stop" }]
                        })
                        .to_string(),
                    )
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, upstream).await;
    });
    let base_url = format!("http://{addr}/v1");

    setup_provider_and_model(
        &app.router,
        &cookie,
        "MockASR",
        &base_url,
        "asr-key",
        "chat",
        "whisper-1",
        "transcription",
    )
    .await;
    let (corr_provider_id, _) = setup_provider_and_model(
        &app.router,
        &cookie,
        "UnsupportedCorr",
        &base_url,
        "corr-key",
        "chat",
        "gpt-corr",
        "correction",
    )
    .await;

    // 1. Concurrent PUT /api/voice/settings and PUT /api/voice/correction must not clobber each other.
    let (_, initial, _) = send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    let mut asr_cfg = initial["config"]["transcription"].clone();
    asr_cfg["language"] = json!("ja");
    asr_cfg["prompt"] = json!("concurrent asr prompt");
    let mut corr_cfg = initial["config"]["correction"].clone();
    corr_cfg["enabled"] = json!(true);
    corr_cfg["systemPrompt"] = json!("concurrent correction prompt");

    let (res_asr, res_corr) = tokio::join!(
        send_json(
            &app.router,
            "PUT",
            "/api/voice/settings",
            &cookie,
            Some(json!({
                "config": {
                    "enabled": true,
                    "transcription": asr_cfg,
                    "totalTimeoutMs": 70_000
                }
            })),
        ),
        send_json(
            &app.router,
            "PUT",
            "/api/voice/correction",
            &cookie,
            Some(json!({ "config": corr_cfg })),
        ),
    );
    assert_eq!(res_asr.0, StatusCode::OK, "{}", res_asr.1);
    assert_eq!(res_corr.0, StatusCode::OK, "{}", res_corr.1);

    let (status, merged, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(merged["config"]["transcription"]["language"], json!("ja"));
    assert_eq!(
        merged["config"]["transcription"]["prompt"],
        json!("concurrent asr prompt")
    );
    assert_eq!(merged["config"]["correction"]["enabled"], json!(true));
    assert_eq!(
        merged["config"]["correction"]["systemPrompt"],
        json!("concurrent correction prompt")
    );

    // 2. Unsupported `wire_api` on correction provider fails closed into `correction.status = "failed"`
    //    with warning and NEVER sends credentials to `/v1/chat/completions`.
    {
        let conn = app.db.connect().expect("conn");
        conn.execute(
            "UPDATE model_providers SET wire_api = 'anthropic-messages' WHERE id = ?1",
            rusqlite::params![corr_provider_id],
        )
        .expect("set unsupported wire_api");
    }
    let (status, resp, _) =
        send_audio(&app.router, &cookie, "audio/webm", b"fake-audio".to_vec()).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["text"], json!("raw transcript"));
    assert_eq!(resp["corrected"], json!(false));
    assert_eq!(resp["correction"]["status"], json!("failed"));
    assert!(resp["correction"]["warning"].as_str().is_some());
    assert_eq!(
        chat_hits.load(Ordering::SeqCst),
        0,
        "unsupported wire_api must not fall back to /v1/chat/completions"
    );

    // 3. Invalid/unparseable base_url in BOTH provider and credential metadata fails closed (`hasKey = false`).
    {
        let conn = app.db.connect().expect("conn");
        conn.execute(
            "UPDATE model_providers SET base_url = 'not-a-valid-url' WHERE id = ?1",
            rusqlite::params![corr_provider_id],
        )
        .expect("corrupt provider url");
        let rows: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT key, value FROM kv_state WHERE namespace = 'web_upstream_credentials'",
                )
                .expect("prep");
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("map")
                .map(|r| r.expect("row"))
                .collect()
        };
        let mut updated_cred_rows = 0usize;
        for (key, value) in rows {
            if key.ends_with(&format!("\0profile:{corr_provider_id}")) {
                let mut envelope: Value = serde_json::from_str(&value).expect("envelope");
                envelope["baseUrl"] = json!("not-a-valid-url");
                conn.execute(
                    "UPDATE kv_state SET value = ?1 WHERE namespace = 'web_upstream_credentials' AND key = ?2",
                    rusqlite::params![envelope.to_string(), key],
                )
                .expect("corrupt cred url");
                updated_cred_rows += 1;
            }
        }
        assert_eq!(
            updated_cred_rows, 1,
            "must mutate the exact correction credential row"
        );
    }
    let (status, after_corrupt_url, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{after_corrupt_url}");
    assert_eq!(
        after_corrupt_url["correctionHasApiKey"],
        json!(false),
        "invalid base_url on both provider and credential must fail closed"
    );

    server.abort();
}

#[tokio::test]
async fn failed_legacy_v1_migration_rolls_back_partial_writes_on_get_and_reset() {
    let app = test_app();
    let cookie = login(&app.router).await;
    let (_, me, _) = send_json(&app.router, "GET", "/api/auth/me", &cookie, None).await;
    let owner_id = me["id"].as_str().expect("owner id").to_string();

    // Seed an existing provider + DISABLED model in the catalog so stage 2 (correction)
    // fails `save_model_service_in_tx` AFTER stage 1 (transcription) inserts a legacy provider/model.
    let (status, corr_provider, _) = send_json(
        &app.router,
        "POST",
        "/api/model-providers",
        &cookie,
        Some(json!({
            "name": "ExistingCorr",
            "baseUrl": "https://api.corr.invalid/v1",
            "apiKey": "corr-key",
            "wireApi": "chat",
            "isEnabled": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{corr_provider}");
    let corr_provider_id = corr_provider["id"]
        .as_str()
        .expect("provider id")
        .to_string();

    let (status, disabled_model, _) = send_json(
        &app.router,
        "POST",
        "/api/model-configs",
        &cookie,
        Some(json!({
            "modelId": "disabled-corr-model",
            "displayName": "Disabled Corr",
            "provider": "ExistingCorr",
            "providerId": corr_provider_id,
            "isEnabled": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{disabled_model}");

    let asr_profile = uuid::Uuid::new_v4().to_string();
    let legacy_v1 = json!({
        "config": {
            "enabled": true,
            "transcription": {
                "provider": "groq",
                "providerId": null,
                "baseUrl": "https://api.groq.com/openai/v1",
                "model": "whisper-large-v3",
                "language": "zh",
                "prompt": "",
                "timeoutMs": 90_000
            },
            "correction": {
                "enabled": true,
                "provider": "ExistingCorr",
                "providerId": corr_provider_id,
                "baseUrl": "https://api.corr.invalid/v1",
                "model": "disabled-corr-model",
                "systemPrompt": "Fix typos.",
                "reasoningEffort": "high",
                "timeoutMs": 15_000
            },
            "totalTimeoutMs": 105_000
        },
        "credentialProfile": asr_profile,
        "correctionCredentialProfile": null
    });
    {
        let conn = app.db.connect().expect("conn");
        conn.execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at)
             VALUES ('voice_settings', ?1, ?2, 1)",
            rusqlite::params![owner_id, legacy_v1.to_string()],
        )
        .expect("insert partially failing v1 record");
    }

    // 1. GET /api/voice/settings must report `recoveryRequired: true` AND roll back stage 1's
    //    `voice-legacy-*` provider/model/service inserts completely.
    let (status, body, _) =
        send_json(&app.router, "GET", "/api/voice/settings", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recoveryRequired"], json!(true));
    assert_eq!(
        body["config"]["transcription"]["provider"],
        json!("unconfigured")
    );
    {
        let conn = app.db.connect().expect("conn");
        let legacy_providers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM model_providers WHERE id LIKE 'voice-legacy-%'",
                [],
                |row| row.get(0),
            )
            .expect("count legacy providers");
        let transcription_members: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM model_service_members WHERE service = 'transcription'",
                [],
                |row| row.get(0),
            )
            .expect("count transcription members");
        assert_eq!(
            legacy_providers, 0,
            "GET rollback must leave no orphaned legacy providers"
        );
        assert_eq!(
            transcription_members, 0,
            "GET rollback must leave no orphaned transcription service members"
        );
    }

    // 2. PUT /api/voice/settings with `resetOptions: true` must also roll back stage 1 via SAVEPOINT
    //    before resetting `voice_settings` to clean v2 defaults.
    let (status, reset_resp, _) = send_json(
        &app.router,
        "PUT",
        "/api/voice/settings",
        &cookie,
        Some(json!({
            "config": {
                "enabled": false,
                "transcription": body["config"]["transcription"],
                "totalTimeoutMs": 135_000
            },
            "resetOptions": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reset_resp}");
    assert!(reset_resp.get("recoveryRequired").is_none());
    {
        let conn = app.db.connect().expect("conn");
        let legacy_providers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM model_providers WHERE id LIKE 'voice-legacy-%'",
                [],
                |row| row.get(0),
            )
            .expect("count legacy providers after reset");
        let transcription_members: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM model_service_members WHERE service = 'transcription'",
                [],
                |row| row.get(0),
            )
            .expect("count transcription members after reset");
        assert_eq!(
            legacy_providers, 0,
            "resetOptions SAVEPOINT rollback must leave no orphaned legacy providers"
        );
        assert_eq!(
            transcription_members, 0,
            "resetOptions SAVEPOINT rollback must leave no orphaned transcription members"
        );
    }
}
