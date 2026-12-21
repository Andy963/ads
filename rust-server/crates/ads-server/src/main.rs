use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ads_auth::{AuthConfig, AuthService, InitAdminOutcome, ResetAdminOutcome};
use ads_http::{
    CookieSecureMode, NATIVE_AGENT_ID, RouterConfig, RoutingPromptRunner, RuntimeRegistry,
    RuntimeRegistryConfig, WebSocketConfig, WebSocketHub, WebSocketScheduleNotifier, build_router,
    detect_workspace_root, parse_allowed_origins, resolve_allowed_dirs, resolve_client_dir,
};
use ads_native::{
    ModelResolver, NativePromptRunner, NativePromptRunnerOptions, NativeScheduleCompiler,
};
use ads_runtime::PromptQueueRunner;
use ads_runtime::scheduler::{ScheduleExecutor, SchedulerRuntime, SchedulerRuntimeOptions};
use ads_state::{
    CREDENTIAL_MASTER_KEY_ENV, DoctorCheck, DoctorReport, STATE_SCHEMA_VERSION, StateDb,
    UpstreamCredentialStore, WORKSPACE_SCHEMA_VERSION, WorkspaceDb, backup_databases,
    inspect_database_readonly, resolve_ads_state_dir, resolve_state_db_path,
    resolve_workspaces_db_path,
};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("init-admin") => std::process::exit(run_init_admin(&args[2..])?),
        Some("reset-admin") => std::process::exit(run_reset_admin(&args[2..])?),
        Some("rotate-credential-key") => std::process::exit(run_rotate_credential_key(&args[2..])?),
        Some("backup") => std::process::exit(run_backup(&args[2..])?),
        Some("doctor") => std::process::exit(run_doctor(&args[2..])?),
        _ => {}
    }

    let auth_config = match AuthConfig::from_env_for_server() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("[ads-rust] configuration error: {error}");
            std::process::exit(1);
        }
    };

    let host = std::env::var("ADS_WEB_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("ADS_WEB_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .unwrap_or(8787);
    let address: SocketAddr = format!("{host}:{port}").parse()?;

    let db_path = resolve_state_db_path();
    let credential_store = UpstreamCredentialStore::for_state_db(&db_path);
    if let Err(error) = credential_store.validate_configuration() {
        eprintln!("[ads-rust] configuration error: {error}");
        std::process::exit(1);
    }
    let state_db = StateDb::open(&db_path)?;
    if let Ok(connection) = state_db.connect() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(1);
        if let Err(error) = ads_state::fail_interrupted_subagent_sessions(&connection, now) {
            eprintln!("[ads-rust] failed to reconcile interrupted subagent sessions: {error}");
        }
    }
    let workspaces_db_path = resolve_workspaces_db_path();
    let workspace_db = Arc::new(WorkspaceDb::open(&workspaces_db_path)?);
    let websocket_hub = Arc::new(WebSocketHub::new(WebSocketConfig::from_env()));
    if let Ok(legacy_runtime) = std::env::var("ADS_AGENT_RUNTIME") {
        let trimmed = legacy_runtime.trim();
        if !trimmed.is_empty() {
            eprintln!(
                "[ads-rust] ignoring deprecated ADS_AGENT_RUNTIME={trimmed}; runtime selection defaults to '{NATIVE_AGENT_ID}' and is managed via client UI"
            );
        }
    }
    let current_dir = std::env::current_dir()?;
    let fallback_allowed_dir = detect_workspace_root(&current_dir);
    let state_dir = resolve_ads_state_dir();
    let model_resolver =
        ModelResolver::new(state_db.clone()).with_credential_store(credential_store.clone());
    let mut native_options =
        NativePromptRunnerOptions::new(state_db.clone(), model_resolver.clone());
    native_options.agent_id = NATIVE_AGENT_ID.to_string();
    native_options.workspace_state_dir = Some(state_dir.clone());
    native_options.workspaces_db_path = Some(workspaces_db_path.clone());
    let native_runner = Arc::new(NativePromptRunner::new(native_options));

    let mut registry_config = RuntimeRegistryConfig::new(
        state_db.clone(),
        state_dir.clone(),
        fallback_allowed_dir.clone(),
    );
    registry_config.workspaces_db_path = workspaces_db_path.clone();
    registry_config.native_runner = Some(native_runner.clone());
    registry_config.native_scheduler = Some(native_runner);
    let runtime_registry = RuntimeRegistry::new(registry_config);
    runtime_registry.attach_ws_hub(Arc::clone(&websocket_hub));
    let startup_probe = runtime_registry.spawn_startup_probe();

    let routing_runner = Arc::new(RoutingPromptRunner::new(Arc::clone(&runtime_registry)));
    let prompt_runner: Arc<dyn PromptQueueRunner> = routing_runner.clone();
    let schedule_executor: Arc<dyn ScheduleExecutor> = routing_runner;

    let schedule_compiler = Arc::new(NativeScheduleCompiler::new(model_resolver));
    let auth = Arc::new(AuthService::new(state_db, auth_config));
    let allowed_dirs_raw = std::env::var("ALLOWED_DIRS").ok();
    let allowed_dirs = resolve_allowed_dirs(allowed_dirs_raw.as_deref(), &fallback_allowed_dir);
    let allowed_origins =
        parse_allowed_origins(std::env::var("ADS_WEB_ALLOWED_ORIGINS").ok().as_deref());
    let scheduler = SchedulerRuntime::new(
        SchedulerRuntimeOptions::new(workspace_db.clone(), schedule_executor).with_notifier(
            Arc::new(WebSocketScheduleNotifier::new(Arc::clone(&websocket_hub))),
        ),
    );
    scheduler.register_workspace(&fallback_allowed_dir.to_string_lossy());
    scheduler.start();
    let client_dir = resolve_client_dir(&current_dir);
    let config = RouterConfig::new(
        CookieSecureMode::from_env(),
        allowed_dirs,
        allowed_origins,
        workspace_db,
        fallback_allowed_dir.clone(),
    )
    .with_client_dir(Some(client_dir))
    .with_workspace_state_dir(state_dir)
    .with_prompt_queue_runner(prompt_runner)
    .with_schedule_compiler(schedule_compiler)
    .with_scheduler(Arc::clone(&scheduler))
    .with_websocket_hub(Arc::clone(&websocket_hub))
    .with_runtime_registry(Arc::clone(&runtime_registry))
    .with_credential_store(credential_store);
    let app = build_router(auth, config);

    let listener = TcpListener::bind(address).await?;
    println!(
        "[ads-rust] listening on http://{} (state: {}, workspaces: {}, default_agent: {})",
        listener.local_addr()?,
        db_path.display(),
        workspaces_db_path.display(),
        runtime_registry.default_active_agent_id()
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    websocket_hub.cancel_subagent_watchers();
    scheduler.stop();
    startup_probe.abort();
    runtime_registry.shutdown_all().await;
    Ok(())
}

fn run_init_admin(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let username = flag_value(args, "--username").unwrap_or_default();
    let password_from_flag = flag_value(args, "--password");
    let password_from_stdin = has_flag(args, "--password-stdin");
    if username.trim().is_empty()
        || (password_from_flag.is_none() && !password_from_stdin)
        || (password_from_flag.is_some() && password_from_stdin)
    {
        print_init_admin_usage();
        return Ok(2);
    }

    let password = if password_from_stdin {
        read_password_from_stdin()?
    } else {
        password_from_flag.unwrap_or_default()
    };

    let state_db = StateDb::open(resolve_state_db_path())?;
    let auth = AuthService::new(state_db, AuthConfig::from_env());
    match auth.init_admin(&username, &password)? {
        InitAdminOutcome::Created { .. } => {
            println!("OK");
            Ok(0)
        }
        InitAdminOutcome::AlreadyInitialized => {
            println!("Already initialized");
            Ok(1)
        }
        InitAdminOutcome::InvalidInput(message) => {
            eprintln!("Error: {message}");
            Ok(2)
        }
    }
}

fn run_reset_admin(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let username = flag_value(args, "--username")
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.')
        .to_string();
    if username.is_empty() {
        print_reset_admin_usage();
        return Ok(2);
    }

    let password_from_flag = flag_value(args, "--password");
    let password_from_stdin = has_flag(args, "--password-stdin");
    if password_from_flag.is_some() && password_from_stdin {
        eprintln!("Error: use either --password or --password-stdin, not both.");
        return Ok(2);
    }
    if password_from_flag.is_none() && !password_from_stdin {
        print_reset_admin_usage();
        return Ok(2);
    }

    let password = if password_from_stdin {
        read_password_from_stdin()?
    } else {
        password_from_flag.unwrap_or_default()
    };
    if password.is_empty() {
        eprintln!("Error: password is empty.");
        return Ok(2);
    }

    let state_db = StateDb::open(resolve_state_db_path())?;
    let auth = AuthService::new(state_db, AuthConfig::from_env());
    match auth.reset_admin(&username, &password) {
        Ok(ResetAdminOutcome::Created { user_id, username }) => {
            println!("OK (created user={username} id={user_id})");
            Ok(0)
        }
        Ok(ResetAdminOutcome::Updated {
            user_id,
            username,
            previous_username,
        }) => {
            println!("OK (updated user={username} id={user_id} prev={previous_username})");
            Ok(0)
        }
        Ok(ResetAdminOutcome::InvalidInput(message)) => {
            eprintln!("{message}");
            Ok(1)
        }
        Err(error) => {
            eprintln!("{error}");
            Ok(1)
        }
    }
}

fn run_rotate_credential_key(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--help" | "-h" => {
                print_rotate_credential_key_usage();
                return Ok(0);
            }
            other => {
                eprintln!("Error: unknown option '{other}'.");
                print_rotate_credential_key_usage();
                return Ok(2);
            }
        }
    }

    let db_path = resolve_state_db_path();
    let store = UpstreamCredentialStore::for_state_db(&db_path);
    if !store.has_dedicated_master_key() {
        eprintln!(
            "Error: {CREDENTIAL_MASTER_KEY_ENV} must be set to a non-empty secret to run rotate-credential-key."
        );
        return Ok(2);
    }
    if let Err(error) = store.validate_configuration() {
        eprintln!("Error: {error}");
        return Ok(2);
    }

    match store.rotate_all_in_existing_db_path(&db_path, dry_run) {
        Ok(report) => {
            let key_id = report.target_key_id.as_deref().unwrap_or("legacy-v1");
            if report.dry_run {
                println!(
                    "DRY-RUN OK (total={} would_rotate={} already_active={} target_version={} target_key_id={})",
                    report.total,
                    report.rotated,
                    report.skipped_already_active,
                    report.target_version,
                    key_id
                );
            } else {
                println!(
                    "OK (total={} rotated={} already_active={} target_version={} target_key_id={})",
                    report.total,
                    report.rotated,
                    report.skipped_already_active,
                    report.target_version,
                    key_id
                );
            }
            Ok(0)
        }
        Err(error) => {
            eprintln!("Error: {error}");
            Ok(1)
        }
    }
}

fn print_rotate_credential_key_usage() {
    eprintln!("Usage: ads-server rotate-credential-key [--dry-run]");
}

fn run_backup(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let mut out_dir: Option<PathBuf> = None;
    let mut json_output = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--out" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("Error: --out requires a directory path.");
                    print_backup_usage();
                    return Ok(2);
                };
                if value.trim().is_empty() || matches!(value.as_str(), "--json" | "--help" | "-h") {
                    eprintln!("Error: --out requires a valid directory path.");
                    print_backup_usage();
                    return Ok(2);
                }
                out_dir = Some(PathBuf::from(value));
                index += 2;
            }
            "--json" => {
                json_output = true;
                index += 1;
            }
            "--help" | "-h" => {
                print_backup_usage();
                return Ok(0);
            }
            other if other.starts_with("--out=") => {
                let value = &other["--out=".len()..];
                if value.trim().is_empty() {
                    eprintln!("Error: --out requires a non-empty directory path.");
                    print_backup_usage();
                    return Ok(2);
                }
                out_dir = Some(PathBuf::from(value));
                index += 1;
            }
            other => {
                eprintln!("Error: unknown option '{other}'.");
                print_backup_usage();
                return Ok(2);
            }
        }
    }

    let Some(out_dir) = out_dir.filter(|path| !path.as_os_str().is_empty()) else {
        eprintln!("Error: --out <dir> is required.");
        print_backup_usage();
        return Ok(2);
    };

    let state_db_path = resolve_state_db_path();
    let workspaces_db_path = resolve_workspaces_db_path();
    match backup_databases(&state_db_path, &workspaces_db_path, &out_dir) {
        Ok(manifest) => {
            if json_output {
                println!("{}", manifest.to_pretty_json()?);
            } else {
                println!(
                    "OK (dir={} state=v{}/{}B workspaces=v{}/{}B manifest=manifest.json)",
                    out_dir.display(),
                    manifest.databases.state.schema_version,
                    manifest.databases.state.size_bytes,
                    manifest.databases.workspaces.schema_version,
                    manifest.databases.workspaces.size_bytes,
                );
            }
            Ok(0)
        }
        Err(error) => {
            eprintln!("Error: {error}");
            Ok(1)
        }
    }
}

fn print_backup_usage() {
    eprintln!("Usage: ads-server backup --out <dir> [--json]");
}

fn run_doctor(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let mut json_output = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_output = true,
            "--help" | "-h" => {
                print_doctor_usage();
                return Ok(0);
            }
            other => {
                eprintln!("Error: unknown option '{other}'.");
                print_doctor_usage();
                return Ok(2);
            }
        }
    }

    let state_db_path = resolve_state_db_path();
    let workspaces_db_path = resolve_workspaces_db_path();
    let mut checks = Vec::with_capacity(5);

    let state_db_ok = match inspect_database_readonly(&state_db_path, "state", STATE_SCHEMA_VERSION)
    {
        Ok(inspection) => {
            checks.push(DoctorCheck {
                name: "state_db".to_string(),
                ok: true,
                detail: format!(
                    "ok (schema_version={}, integrity={})",
                    inspection.schema_version, inspection.integrity
                ),
            });
            true
        }
        Err(error) => {
            checks.push(DoctorCheck {
                name: "state_db".to_string(),
                ok: false,
                detail: error,
            });
            false
        }
    };

    match inspect_database_readonly(&workspaces_db_path, "workspaces", WORKSPACE_SCHEMA_VERSION) {
        Ok(inspection) => {
            checks.push(DoctorCheck {
                name: "workspaces_db".to_string(),
                ok: true,
                detail: format!(
                    "ok (schema_version={}, integrity={})",
                    inspection.schema_version, inspection.integrity
                ),
            });
        }
        Err(error) => {
            checks.push(DoctorCheck {
                name: "workspaces_db".to_string(),
                ok: false,
                detail: error,
            });
        }
    }

    match AuthConfig::from_env_for_server() {
        Ok(_) => checks.push(DoctorCheck {
            name: "session_pepper".to_string(),
            ok: true,
            detail: "configured".to_string(),
        }),
        Err(error) => checks.push(DoctorCheck {
            name: "session_pepper".to_string(),
            ok: false,
            detail: error.to_string(),
        }),
    }

    let credential_store = UpstreamCredentialStore::for_state_db(&state_db_path);
    let credential_config_ok = match credential_store.validate_configuration() {
        Ok(()) => {
            let mode = if credential_store.has_dedicated_master_key() {
                "master_key"
            } else {
                "legacy_fallback"
            };
            checks.push(DoctorCheck {
                name: "credential_config".to_string(),
                ok: true,
                detail: format!("valid (mode={mode})"),
            });
            true
        }
        Err(error) => {
            checks.push(DoctorCheck {
                name: "credential_config".to_string(),
                ok: false,
                detail: error.to_string(),
            });
            false
        }
    };

    if state_db_ok && credential_config_ok {
        match credential_store.verify_all_in_existing_db_path(&state_db_path) {
            Ok(verified) => checks.push(DoctorCheck {
                name: "upstream_credentials".to_string(),
                ok: true,
                detail: format!("ok (verified={verified})"),
            }),
            Err(error) => checks.push(DoctorCheck {
                name: "upstream_credentials".to_string(),
                ok: false,
                detail: error.to_string(),
            }),
        }
    } else {
        checks.push(DoctorCheck {
            name: "upstream_credentials".to_string(),
            ok: false,
            detail: "skipped because prerequisite state_db or credential_config check failed"
                .to_string(),
        });
    }

    let report = DoctorReport::from_checks(checks);
    if json_output {
        println!("{}", report.to_pretty_json()?);
    } else {
        println!("{}", report.render_text());
    }
    Ok(if report.ok { 0 } else { 1 })
}

fn print_doctor_usage() {
    eprintln!("Usage: ads-server doctor [--json]");
}

fn read_password_from_stdin() -> Result<String, std::io::Error> {
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
    Ok(input.trim_end_matches(['\r', '\n']).to_string())
}

fn print_reset_admin_usage() {
    eprintln!("Usage: ads-server reset-admin --username <u> --password <p>");
    eprintln!("   Or: ads-server reset-admin --username <u> --password-stdin");
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let mut index = 0;
    while index < args.len() {
        let value = &args[index];
        if value == name {
            return args.get(index + 1).cloned();
        }
        if let Some(value) = value.strip_prefix(&prefix) {
            return Some(value.to_string());
        }
        index += 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter()
        .any(|value| value == name || value.starts_with(&format!("{name}=")))
}

fn print_init_admin_usage() {
    eprintln!("Usage: ads-server init-admin --username <u> --password <p>");
    eprintln!("   Or: ads-server init-admin --username <u> --password-stdin");
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
