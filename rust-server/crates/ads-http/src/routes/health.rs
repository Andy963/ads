use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use ads_state::{SqliteMetricsSnapshot, probe_database_readonly, sqlite_metrics_snapshot};
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::{PeerIp, require_session};
use crate::AppState;
use crate::error::ApiError;

const READYZ_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const READYZ_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadinessResponse {
    status: &'static str,
    checks: ReadinessChecks,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadinessChecks {
    state_db: DependencyCheck,
    workspaces_db: DependencyCheck,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DependencyCheck {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthMetricsResponse {
    uptime_seconds: u64,
    websocket: WebSocketHealthMetrics,
    sqlite: SqliteHealthMetrics,
    scheduler: SchedulerHealthMetrics,
    runtimes: RuntimeHealthMetrics,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WebSocketHealthMetrics {
    active_connections: usize,
    active_physical_connections: usize,
    outbound_queue_overflows: u64,
    slow_client_disconnects: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SqliteHealthMetrics {
    busy_retries: u64,
    busy_recoveries: u64,
    busy_exhausted_failures: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerHealthMetrics {
    configured: bool,
    enabled: bool,
    running: bool,
    registered_workspaces: usize,
    in_flight_workspaces: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeHealthMetrics {
    configured: bool,
    agents: Vec<RuntimeAgentHealthSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeAgentHealthSummary {
    id: String,
    kind: String,
    ready: bool,
}

pub(super) async fn livez() -> Response {
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("ok"))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    insert_no_store(&mut response);
    response
}

pub(super) async fn readyz(State(state): State<AppState>) -> Response {
    let state_db_path = state.auth.db().path().to_path_buf();
    let workspace_db_path = state.workspace_db.path().to_path_buf();
    let (state_db, workspaces_db) =
        tokio::join!(probe_db(state_db_path), probe_db(workspace_db_path));

    let ready = state_db.ok && workspaces_db.ok;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = ReadinessResponse {
        status: if ready { "ready" } else { "not_ready" },
        checks: ReadinessChecks {
            state_db,
            workspaces_db,
        },
    };
    let mut response = (status, Json(body)).into_response();
    insert_no_store(&mut response);
    response
}

pub(super) async fn json_metrics(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_session(&state, &headers, peer_ip).await?;
    let snapshot = collect_metrics(&state);
    let mut response = (StatusCode::OK, Json(snapshot)).into_response();
    insert_no_store(&mut response);
    Ok(response)
}

pub(super) async fn prometheus_metrics(
    State(state): State<AppState>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = require_session(&state, &headers, peer_ip).await {
        let mut response = error.into_response();
        insert_no_store(&mut response);
        return response;
    }
    let snapshot = collect_metrics(&state);
    let rendered = render_prometheus(&snapshot);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(Body::from(rendered))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    insert_no_store(&mut response);
    response
}

async fn probe_db(path: PathBuf) -> DependencyCheck {
    let probe = tokio::task::spawn_blocking(move || {
        probe_database_readonly(&path, READYZ_SQLITE_BUSY_TIMEOUT)
    });
    match tokio::time::timeout(READYZ_CHECK_TIMEOUT, probe).await {
        Ok(Ok(Ok(_version))) => DependencyCheck {
            ok: true,
            error: None,
        },
        Ok(Ok(Err(_))) | Ok(Err(_)) => DependencyCheck {
            ok: false,
            error: Some("unavailable"),
        },
        Err(_) => DependencyCheck {
            ok: false,
            error: Some("timeout"),
        },
    }
}

fn collect_metrics(state: &AppState) -> HealthMetricsResponse {
    let ws_snapshot = state.ws.metrics().snapshot();
    let sqlite_snapshot: SqliteMetricsSnapshot = sqlite_metrics_snapshot();
    let scheduler = match state.scheduler.as_ref() {
        Some(scheduler) => {
            let status = scheduler.status_snapshot();
            SchedulerHealthMetrics {
                configured: true,
                enabled: status.enabled,
                running: status.running,
                registered_workspaces: status.registered_workspaces,
                in_flight_workspaces: status.in_flight_workspaces,
            }
        }
        None => SchedulerHealthMetrics {
            configured: false,
            enabled: false,
            running: false,
            registered_workspaces: 0,
            in_flight_workspaces: 0,
        },
    };
    let runtimes = match state.runtime_registry.as_ref() {
        Some(registry) => RuntimeHealthMetrics {
            configured: true,
            agents: registry
                .list_agents()
                .into_iter()
                .map(|agent| RuntimeAgentHealthSummary {
                    id: agent.id,
                    kind: agent.kind,
                    ready: agent.ready,
                })
                .collect(),
        },
        None => RuntimeHealthMetrics {
            configured: false,
            agents: Vec::new(),
        },
    };

    HealthMetricsResponse {
        uptime_seconds: state.started_at.elapsed().as_secs(),
        websocket: WebSocketHealthMetrics {
            active_connections: state.ws.active_connection_count(),
            active_physical_connections: state.ws.active_physical_connection_count(),
            outbound_queue_overflows: ws_snapshot.outbound_queue_overflows,
            slow_client_disconnects: ws_snapshot.slow_client_disconnects,
        },
        sqlite: SqliteHealthMetrics {
            busy_retries: sqlite_snapshot.busy_retries,
            busy_recoveries: sqlite_snapshot.busy_recoveries,
            busy_exhausted_failures: sqlite_snapshot.busy_exhausted_failures,
        },
        scheduler,
        runtimes,
    }
}

fn render_prometheus(metrics: &HealthMetricsResponse) -> String {
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "# HELP ads_uptime_seconds Process uptime in seconds.");
    let _ = writeln!(out, "# TYPE ads_uptime_seconds gauge");
    let _ = writeln!(out, "ads_uptime_seconds {}", metrics.uptime_seconds);

    let _ = writeln!(
        out,
        "# HELP ads_ws_active_connections Active logical WebSocket lane connections."
    );
    let _ = writeln!(out, "# TYPE ads_ws_active_connections gauge");
    let _ = writeln!(
        out,
        "ads_ws_active_connections {}",
        metrics.websocket.active_connections
    );

    let _ = writeln!(
        out,
        "# HELP ads_ws_active_physical_connections Active physical WebSocket client connections."
    );
    let _ = writeln!(out, "# TYPE ads_ws_active_physical_connections gauge");
    let _ = writeln!(
        out,
        "ads_ws_active_physical_connections {}",
        metrics.websocket.active_physical_connections
    );

    let _ = writeln!(
        out,
        "# HELP ads_ws_outbound_queue_overflows_total Total WebSocket outbound queue overflow events."
    );
    let _ = writeln!(out, "# TYPE ads_ws_outbound_queue_overflows_total counter");
    let _ = writeln!(
        out,
        "ads_ws_outbound_queue_overflows_total {}",
        metrics.websocket.outbound_queue_overflows
    );

    let _ = writeln!(
        out,
        "# HELP ads_ws_slow_client_disconnects_total Total WebSocket disconnects due to slow client overflow."
    );
    let _ = writeln!(out, "# TYPE ads_ws_slow_client_disconnects_total counter");
    let _ = writeln!(
        out,
        "ads_ws_slow_client_disconnects_total {}",
        metrics.websocket.slow_client_disconnects
    );

    let _ = writeln!(
        out,
        "# HELP ads_sqlite_busy_retries_total Total SQLite busy/locked retry attempts."
    );
    let _ = writeln!(out, "# TYPE ads_sqlite_busy_retries_total counter");
    let _ = writeln!(
        out,
        "ads_sqlite_busy_retries_total {}",
        metrics.sqlite.busy_retries
    );

    let _ = writeln!(
        out,
        "# HELP ads_sqlite_busy_recoveries_total Total SQLite operations recovered after busy/locked retries."
    );
    let _ = writeln!(out, "# TYPE ads_sqlite_busy_recoveries_total counter");
    let _ = writeln!(
        out,
        "ads_sqlite_busy_recoveries_total {}",
        metrics.sqlite.busy_recoveries
    );

    let _ = writeln!(
        out,
        "# HELP ads_sqlite_busy_exhausted_failures_total Total SQLite operations that failed after exhausting busy/locked retries."
    );
    let _ = writeln!(
        out,
        "# TYPE ads_sqlite_busy_exhausted_failures_total counter"
    );
    let _ = writeln!(
        out,
        "ads_sqlite_busy_exhausted_failures_total {}",
        metrics.sqlite.busy_exhausted_failures
    );

    let _ = writeln!(
        out,
        "# HELP ads_scheduler_enabled Whether the scheduler is configured and enabled (1 or 0)."
    );
    let _ = writeln!(out, "# TYPE ads_scheduler_enabled gauge");
    let _ = writeln!(
        out,
        "ads_scheduler_enabled {}",
        u8::from(metrics.scheduler.configured && metrics.scheduler.enabled)
    );

    let _ = writeln!(
        out,
        "# HELP ads_scheduler_running Whether the scheduler background loop is running (1 or 0)."
    );
    let _ = writeln!(out, "# TYPE ads_scheduler_running gauge");
    let _ = writeln!(
        out,
        "ads_scheduler_running {}",
        u8::from(metrics.scheduler.running)
    );

    let _ = writeln!(
        out,
        "# HELP ads_scheduler_registered_workspaces Number of workspaces registered with the scheduler."
    );
    let _ = writeln!(out, "# TYPE ads_scheduler_registered_workspaces gauge");
    let _ = writeln!(
        out,
        "ads_scheduler_registered_workspaces {}",
        metrics.scheduler.registered_workspaces
    );

    let _ = writeln!(
        out,
        "# HELP ads_scheduler_in_flight_workspaces Number of workspaces currently executing a scheduler tick."
    );
    let _ = writeln!(out, "# TYPE ads_scheduler_in_flight_workspaces gauge");
    let _ = writeln!(
        out,
        "ads_scheduler_in_flight_workspaces {}",
        metrics.scheduler.in_flight_workspaces
    );

    if !metrics.runtimes.agents.is_empty() {
        let _ = writeln!(
            out,
            "# HELP ads_runtime_agent_ready Runtime agent readiness (1 = ready, 0 = not ready)."
        );
        let _ = writeln!(out, "# TYPE ads_runtime_agent_ready gauge");
        for agent in &metrics.runtimes.agents {
            let _ = writeln!(
                out,
                "ads_runtime_agent_ready{{id=\"{}\",kind=\"{}\"}} {}",
                escape_prom_label(&agent.id),
                escape_prom_label(&agent.kind),
                u8::from(agent.ready)
            );
        }
    }

    out
}

fn escape_prom_label(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn insert_no_store(response: &mut Response) {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}
