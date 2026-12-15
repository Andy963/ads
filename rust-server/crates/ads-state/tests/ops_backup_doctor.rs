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

    // Unsupported negative schema version on workspaces.db is rejected cleanly.
    let ws_conn = workspace_db.connect().expect("ws conn for negative");
    ws_conn
        .execute("UPDATE schema_version SET version = -1 WHERE id = 1", [])
        .expect("set negative version");
    drop(ws_conn);
    let err = inspect_database_readonly(&workspaces_path, "workspaces", WORKSPACE_SCHEMA_VERSION)
        .expect_err("negative schema rejected");
    assert!(
        err.contains("unsupported negative schema version -1"),
        "{err}"
    );

    // Empty 0-byte file reports missing schema_version table instead of passing integrity_check.
    let empty_db = dir.path().join("empty.db");
    fs::write(&empty_db, b"").expect("create empty db");
    let err = inspect_database_readonly(&empty_db, "state", STATE_SCHEMA_VERSION)
        .expect_err("empty db rejected");
    assert!(err.contains("missing schema_version table"), "{err}");

    // Corrupted state.db fails integrity/open check.
    fs::write(&state_path, b"corrupted-not-sqlite").expect("corrupt state");
    assert!(inspect_database_readonly(&state_path, "state", STATE_SCHEMA_VERSION).is_err());
}

#[cfg(unix)]
#[test]
fn backup_preflight_preserves_existing_dir_permissions_and_rejects_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempdir().expect("temp dir");
    let state_path = dir.path().join("state.db");
    let workspaces_path = dir.path().join("workspaces.db");
    let _state_db = StateDb::open(&state_path).expect("state db");
    let _workspace_db = WorkspaceDb::open(&workspaces_path).expect("workspace db");

    // 1. Pre-existing directory with a conflicting file keeps its original permissions untouched.
    let conflict_dir = dir.path().join("conflict-dir");
    fs::create_dir(&conflict_dir).expect("create conflict dir");
    fs::set_permissions(&conflict_dir, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    fs::write(conflict_dir.join("manifest.json"), b"existing").expect("seed manifest");
    let err = backup_databases(&state_path, &workspaces_path, &conflict_dir)
        .expect_err("conflicting manifest rejected");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(
        fs::metadata(&conflict_dir)
            .expect("conflict dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert!(!conflict_dir.join("state.db").exists());

    // 2. Pre-existing empty directory succeeds without altering its mode; output files are 0600.
    let existing_empty = dir.path().join("existing-empty");
    fs::create_dir(&existing_empty).expect("create existing empty");
    fs::set_permissions(&existing_empty, fs::Permissions::from_mode(0o750)).expect("chmod 750");
    backup_databases(&state_path, &workspaces_path, &existing_empty)
        .expect("backup into existing empty dir");
    assert_eq!(
        fs::metadata(&existing_empty)
            .expect("existing empty meta")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    for file in ["state.db", "workspaces.db", "manifest.json"] {
        assert_eq!(
            fs::metadata(existing_empty.join(file))
                .expect("backed file meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // 3. Dangling symlink at a backup target path is rejected without creating its target.
    let symlink_target_dir = dir.path().join("dangling-target-dir");
    fs::create_dir(&symlink_target_dir).expect("create dangling dir");
    let outside_target = dir.path().join("never-create-state.db");
    symlink(&outside_target, symlink_target_dir.join("state.db")).expect("create dangling symlink");
    let err = backup_databases(&state_path, &workspaces_path, &symlink_target_dir)
        .expect_err("dangling symlink rejected");
    assert!(err.to_string().contains("already exists"), "{err}");
    assert!(!outside_target.exists());

    // 4. Symlinked output directory is rejected.
    let real_empty = dir.path().join("real-empty");
    fs::create_dir(&real_empty).expect("create real empty");
    let linked_out = dir.path().join("linked-out");
    symlink(&real_empty, &linked_out).expect("create dir symlink");
    let err = backup_databases(&state_path, &workspaces_path, &linked_out)
        .expect_err("symlinked out_dir rejected");
    assert!(
        err.to_string().contains("must be a real directory"),
        "{err}"
    );
}
