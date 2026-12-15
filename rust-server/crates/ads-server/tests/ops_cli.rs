use std::fs;
use std::process::Command;

use ads_state::{
    CREDENTIAL_KEY_ID_ENV, CREDENTIAL_MASTER_KEY_ENV, CREDENTIAL_PREVIOUS_KEYS_ENV,
    STATE_SCHEMA_VERSION, StateDb, UpstreamCredentialStore, UpstreamCredentials,
    WORKSPACE_SCHEMA_VERSION, WorkspaceDb, inspect_database_readonly,
};
use tempfile::tempdir;

fn ads_server_cmd(state_dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ads-server"));
    cmd.env("ADS_STATE_DIR", state_dir)
        .env_remove("ADS_STATE_DB_PATH")
        .env_remove("ADS_DATABASE_PATH")
        .env_remove("ADS_WORKSPACES_DATABASE_PATH")
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env_remove(CREDENTIAL_MASTER_KEY_ENV)
        .env_remove(CREDENTIAL_KEY_ID_ENV)
        .env_remove(CREDENTIAL_PREVIOUS_KEYS_ENV);
    cmd
}

#[test]
fn backup_and_doctor_cli_end_to_end() {
    let dir = tempdir().expect("temp dir");
    let state_dir = dir.path().join("state");
    let backup_dir = dir.path().join("backup-out");
    let state_path = state_dir.join("state.db");
    let workspaces_path = state_dir.join("workspaces.db");

    let state_db = StateDb::open(&state_path).expect("open state db");
    let workspace_db = WorkspaceDb::open(&workspaces_path).expect("open workspaces db");

    let master_secret = "doctor-cli-master-secret-value";
    let session_pepper = "doctor-cli-session-pepper-value";
    let store = UpstreamCredentialStore::with_master_key(master_secret).with_key_id("k-ops");
    let conn = state_db.connect().expect("state conn");
    store
        .save(
            &conn,
            "user-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "openai".to_string(),
                api_key: "sk-top-secret-api-key".to_string(),
            },
            Some("prov-ops"),
        )
        .expect("save credential");
    drop(conn);

    // 1. Online backup succeeds and produces valid standalone snapshots + manifest.
    let backup_out = ads_server_cmd(&state_dir)
        .args(["backup", "--out"])
        .arg(&backup_dir)
        .arg("--json")
        .output()
        .expect("run backup");
    assert!(
        backup_out.status.success(),
        "backup failed: {}",
        String::from_utf8_lossy(&backup_out.stderr)
    );
    let backup_stdout = String::from_utf8_lossy(&backup_out.stdout);
    assert!(backup_stdout.contains("\"state.db\""));
    assert!(backup_stdout.contains("\"workspaces.db\""));
    assert!(backup_dir.join("manifest.json").is_file());
    inspect_database_readonly(&backup_dir.join("state.db"), "state", STATE_SCHEMA_VERSION)
        .expect("backed state valid");
    inspect_database_readonly(
        &backup_dir.join("workspaces.db"),
        "workspaces",
        WORKSPACE_SCHEMA_VERSION,
    )
    .expect("backed workspaces valid");

    // 2. Doctor exits 0 on healthy state and never leaks secrets.
    let doctor_ok = ads_server_cmd(&state_dir)
        .env("ADS_WEB_SESSION_PEPPER", session_pepper)
        .env(CREDENTIAL_MASTER_KEY_ENV, master_secret)
        .env(CREDENTIAL_KEY_ID_ENV, "k-ops")
        .arg("doctor")
        .output()
        .expect("run doctor ok");
    assert!(
        doctor_ok.status.success(),
        "doctor failed unexpectedly:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&doctor_ok.stdout),
        String::from_utf8_lossy(&doctor_ok.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&doctor_ok.stdout);
    assert!(ok_stdout.contains("Doctor OK"));
    assert!(ok_stdout.contains("verified=1"));
    assert!(!ok_stdout.contains(master_secret));
    assert!(!ok_stdout.contains(session_pepper));
    assert!(!ok_stdout.contains("sk-top-secret-api-key"));

    // 3. Doctor exits non-zero when credential key cannot decrypt stored envelopes.
    let doctor_wrong_key = ads_server_cmd(&state_dir)
        .env("ADS_WEB_SESSION_PEPPER", session_pepper)
        .env(CREDENTIAL_MASTER_KEY_ENV, "wrong-master-key")
        .arg("doctor")
        .output()
        .expect("run doctor wrong key");
    assert_eq!(doctor_wrong_key.status.code(), Some(1));
    let wrong_stdout = String::from_utf8_lossy(&doctor_wrong_key.stdout);
    assert!(wrong_stdout.contains("[FAIL] upstream_credentials"));
    assert!(!wrong_stdout.contains("wrong-master-key"));
    assert!(!wrong_stdout.contains("sk-top-secret-api-key"));

    // 4. Doctor exits non-zero when session pepper is missing.
    let doctor_no_pepper = ads_server_cmd(&state_dir)
        .env(CREDENTIAL_MASTER_KEY_ENV, master_secret)
        .arg("doctor")
        .output()
        .expect("run doctor no pepper");
    assert_eq!(doctor_no_pepper.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&doctor_no_pepper.stdout).contains("[FAIL] session_pepper"));

    // 5. Doctor exits non-zero when workspaces.db has an unsupported future schema version.
    let ws_conn = workspace_db.connect().expect("workspace conn");
    ws_conn
        .execute("UPDATE schema_version SET version = 999 WHERE id = 1", [])
        .expect("bump workspaces schema version");
    drop(ws_conn);
    let doctor_future_schema = ads_server_cmd(&state_dir)
        .env("ADS_WEB_SESSION_PEPPER", session_pepper)
        .env(CREDENTIAL_MASTER_KEY_ENV, master_secret)
        .arg("doctor")
        .output()
        .expect("run doctor future schema");
    assert_eq!(doctor_future_schema.status.code(), Some(1));
    let future_stdout = String::from_utf8_lossy(&doctor_future_schema.stdout);
    assert!(future_stdout.contains("[PASS] state_db"));
    assert!(future_stdout.contains("[FAIL] workspaces_db"));
    assert!(future_stdout.contains("unsupported future schema version 999"));

    // 6. Doctor exits non-zero when state.db is corrupted.
    fs::write(&state_path, b"corrupted-bytes").expect("corrupt state.db");
    let doctor_corrupt = ads_server_cmd(&state_dir)
        .env("ADS_WEB_SESSION_PEPPER", session_pepper)
        .env(CREDENTIAL_MASTER_KEY_ENV, master_secret)
        .arg("doctor")
        .output()
        .expect("run doctor corrupt");
    assert_eq!(doctor_corrupt.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&doctor_corrupt.stdout).contains("[FAIL] state_db"));

    // 7. Doctor against a missing directory exits non-zero without creating databases.
    let empty_dir = dir.path().join("never-created");
    let doctor_missing = ads_server_cmd(&empty_dir)
        .env("ADS_WEB_SESSION_PEPPER", session_pepper)
        .arg("doctor")
        .output()
        .expect("run doctor missing");
    assert_eq!(doctor_missing.status.code(), Some(1));
    assert!(
        !empty_dir.exists(),
        "doctor must never create missing state dir"
    );

    // 8. Invalid CLI flags return usage exit code 2 without creating directories.
    let bad_backup = ads_server_cmd(&state_dir)
        .arg("backup")
        .output()
        .expect("run backup missing --out");
    assert_eq!(bad_backup.status.code(), Some(2));

    let blank_out = ads_server_cmd(&state_dir)
        .args(["backup", "--out", "   "])
        .output()
        .expect("run backup blank --out");
    assert_eq!(blank_out.status.code(), Some(2));

    let flag_as_out = ads_server_cmd(&state_dir)
        .current_dir(dir.path())
        .args(["backup", "--out", "--json"])
        .output()
        .expect("run backup flag as --out");
    assert_eq!(flag_as_out.status.code(), Some(2));
    assert!(
        !dir.path().join("--json").exists(),
        "flag token must not be treated as backup directory"
    );
}
