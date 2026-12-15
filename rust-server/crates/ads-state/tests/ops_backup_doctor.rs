use std::fs;

use ads_state::{
    BACKUP_MANIFEST_VERSION, BackupManifest, STATE_SCHEMA_VERSION, StateDb,
    UpstreamCredentialStore, UpstreamCredentials, WORKSPACE_SCHEMA_VERSION, WorkspaceDb,
    backup_databases, insert_user, inspect_database_readonly,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn sha256_file(path: &std::path::Path) -> String {
    let bytes = fs::read(path).expect("read file for sha256");
    hex::encode(Sha256::digest(&bytes))
}

#[test]
fn backup_captures_uncheckpointed_wal_writes_and_valid_manifest() {
    let dir = tempdir().expect("temp dir");
    let state_path = dir.path().join("state.db");
    let workspaces_path = dir.path().join("workspaces.db");
    let out_dir = dir.path().join("backup");

    let state_db = StateDb::open(&state_path).expect("open state db");
    let workspace_db = WorkspaceDb::open(&workspaces_path).expect("open workspaces db");

    // Keep an active WAL writer open with auto-checkpoint disabled so newly written
    // rows live in the `-wal` file while the online backup runs.
    let state_conn = state_db.connect().expect("state conn");
    state_conn
        .pragma_update(None, "wal_autocheckpoint", 0)
        .expect("disable state autocheckpoint");
    insert_user(&state_db, "u-wal", "wal-admin", "hash", 1_700_000_000).expect("insert user");
    state_conn
        .execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES ('wal_test', 'k1', 'v1', 1)",
            [],
        )
        .expect("write wal row");

    let ws_conn = workspace_db.connect().expect("workspace conn");
    ws_conn
        .pragma_update(None, "wal_autocheckpoint", 0)
        .expect("disable workspace autocheckpoint");
    ws_conn
        .execute(
            "INSERT INTO tasks (id, title, prompt, created_at, workspace_id)
             VALUES ('wal-task-1', 'WAL Task', 'Prompt', 100, 'ws-1')",
            [],
        )
        .expect("insert workspace wal row");

    let manifest = backup_databases(&state_path, &workspaces_path, &out_dir).expect("backup");
    assert_eq!(manifest.version, BACKUP_MANIFEST_VERSION);
    assert_eq!(
        manifest.databases.state.schema_version,
        STATE_SCHEMA_VERSION
    );
    assert_eq!(
        manifest.databases.workspaces.schema_version,
        WORKSPACE_SCHEMA_VERSION
    );

    let backed_state = out_dir.join("state.db");
    let backed_workspaces = out_dir.join("workspaces.db");
    let manifest_path = out_dir.join("manifest.json");
    assert!(backed_state.is_file());
    assert!(backed_workspaces.is_file());
    assert!(manifest_path.is_file());
    assert!(!out_dir.join("state.db-wal").exists());
    assert!(!out_dir.join("workspaces.db-wal").exists());

    assert_eq!(manifest.databases.state.sha256, sha256_file(&backed_state));
    assert_eq!(
        manifest.databases.workspaces.sha256,
        sha256_file(&backed_workspaces)
    );
    let parsed_manifest: BackupManifest =
        serde_json::from_str(&fs::read_to_string(&manifest_path).expect("read manifest"))
            .expect("parse manifest");
    assert_eq!(parsed_manifest, manifest);

    // Verify backed-up standalone databases pass integrity_check and include WAL data.
    inspect_database_readonly(&backed_state, "state", STATE_SCHEMA_VERSION)
        .expect("backed state valid");
    inspect_database_readonly(&backed_workspaces, "workspaces", WORKSPACE_SCHEMA_VERSION)
        .expect("backed workspaces valid");

    let check_state = Connection::open(&backed_state).expect("open backed state");
    let val: String = check_state
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'wal_test' AND key = 'k1'",
            [],
            |row| row.get(0),
        )
        .expect("wal row present in backup");
    assert_eq!(val, "v1");

    let check_ws = Connection::open(&backed_workspaces).expect("open backed workspaces");
    let title: String = check_ws
        .query_row(
            "SELECT title FROM tasks WHERE id = 'wal-task-1'",
            [],
            |row| row.get(0),
        )
        .expect("workspace wal row present in backup");
    assert_eq!(title, "WAL Task");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&out_dir)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for file in [&backed_state, &backed_workspaces, &manifest_path] {
            assert_eq!(
                fs::metadata(file).expect("file meta").permissions().mode() & 0o777,
                0o600
            );
        }
    }

    // Re-running backup into a non-empty destination must fail cleanly.
    let dup = backup_databases(&state_path, &workspaces_path, &out_dir)
        .expect_err("non-empty backup dir rejected");
    assert!(dup.to_string().contains("already exists"), "{dup}");

    drop(state_conn);
    drop(ws_conn);
}

#[test]
fn inspect_and_credential_verification_detect_schema_corruption_and_wrong_key() {
    let dir = tempdir().expect("temp dir");
    let state_path = dir.path().join("state.db");
    let workspaces_path = dir.path().join("workspaces.db");

    let state_db = StateDb::open(&state_path).expect("state db");
    let workspace_db = WorkspaceDb::open(&workspaces_path).expect("workspace db");

    let store_ok = UpstreamCredentialStore::with_master_key("master-secret-1").with_key_id("k1");
    let conn = state_db.connect().expect("state conn");
    store_ok
        .save(
            &conn,
            "user-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "openai".to_string(),
                api_key: "sk-secret-value".to_string(),
            },
            Some("prov-1"),
        )
        .expect("save credential");
    drop(conn);

    assert_eq!(
        store_ok
            .verify_all_in_existing_db_path(&state_path)
            .expect("valid credentials"),
        1
    );

    let store_wrong =
        UpstreamCredentialStore::with_master_key("wrong-master-secret").with_key_id("k2");
    assert!(
        store_wrong
            .verify_all_in_existing_db_path(&state_path)
            .is_err()
    );

    // Unsupported future schema version on workspaces.db is rejected.
    let ws_conn = workspace_db.connect().expect("ws conn");
    ws_conn
        .execute("UPDATE schema_version SET version = 999 WHERE id = 1", [])
        .expect("bump version");
    drop(ws_conn);
    let err = inspect_database_readonly(&workspaces_path, "workspaces", WORKSPACE_SCHEMA_VERSION)
        .expect_err("future schema rejected");
    assert!(
        err.contains("unsupported future schema version 999"),
        "{err}"
    );

    // Corrupted state.db fails integrity/open check.
    fs::write(&state_path, b"corrupted-not-sqlite").expect("corrupt state");
    assert!(inspect_database_readonly(&state_path, "state", STATE_SCHEMA_VERSION).is_err());
}
