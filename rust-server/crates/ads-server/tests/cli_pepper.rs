use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

#[test]
fn web_server_rejects_unset_or_blank_session_pepper_while_admin_cli_remains_usable() {
    let bin = env!("CARGO_BIN_EXE_ads-server");
    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("state.db");
    let workspaces_db = state_dir.join("workspaces.db");

    // 1. Unset ADS_WEB_SESSION_PEPPER -> server startup fails with clear config error.
    let unset_out = Command::new(bin)
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .env("ADS_WORKSPACES_DB_PATH", &workspaces_db)
        .output()
        .expect("run ads-server without pepper");
    assert!(
        !unset_out.status.success(),
        "ads-server must fail when ADS_WEB_SESSION_PEPPER is unset"
    );
    let unset_stderr = String::from_utf8_lossy(&unset_out.stderr);
    assert!(
        unset_stderr.contains("ADS_WEB_SESSION_PEPPER"),
        "expected clear ADS_WEB_SESSION_PEPPER error, got: {unset_stderr}"
    );

    // 2. Blank ADS_WEB_SESSION_PEPPER -> server startup fails with clear config error.
    let blank_out = Command::new(bin)
        .env("ADS_WEB_SESSION_PEPPER", "   ")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .env("ADS_WORKSPACES_DB_PATH", &workspaces_db)
        .output()
        .expect("run ads-server with blank pepper");
    assert!(
        !blank_out.status.success(),
        "ads-server must fail when ADS_WEB_SESSION_PEPPER is blank"
    );
    let blank_stderr = String::from_utf8_lossy(&blank_out.stderr);
    assert!(
        blank_stderr.contains("ADS_WEB_SESSION_PEPPER"),
        "expected clear ADS_WEB_SESSION_PEPPER error, got: {blank_stderr}"
    );

    // 3. init-admin remains runnable without ADS_WEB_SESSION_PEPPER.
    let init_out = Command::new(bin)
        .args([
            "init-admin",
            "--username",
            "admin",
            "--password",
            "secret123",
        ])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("run init-admin");
    assert!(
        init_out.status.success(),
        "init-admin must succeed without ADS_WEB_SESSION_PEPPER; stderr={}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&init_out.stdout).trim(), "OK");

    // 4. reset-admin remains runnable without ADS_WEB_SESSION_PEPPER.
    let reset_out = Command::new(bin)
        .args([
            "reset-admin",
            "--username",
            "admin2",
            "--password",
            "newsecret456",
        ])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("run reset-admin");
    assert!(
        reset_out.status.success(),
        "reset-admin must succeed without ADS_WEB_SESSION_PEPPER; stderr={}",
        String::from_utf8_lossy(&reset_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&reset_out.stdout)
            .trim()
            .starts_with("OK (updated user=admin2"),
        "unexpected reset-admin stdout: {}",
        String::from_utf8_lossy(&reset_out.stdout)
    );

    // 5. Non-empty ADS_WEB_SESSION_PEPPER allows the Web server to start and listen.
    let mut child = Command::new(bin)
        .env("ADS_WEB_SESSION_PEPPER", "valid-test-session-pepper")
        .env_remove("ADS_CREDENTIAL_MASTER_KEY")
        .env_remove("ADS_CREDENTIAL_KEY_ID")
        .env_remove("ADS_CREDENTIAL_PREVIOUS_KEYS")
        .env("ADS_WEB_HOST", "127.0.0.1")
        .env("ADS_WEB_PORT", "0")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .env("ADS_WORKSPACES_DB_PATH", &workspaces_db)
        .env("ADS_CODEX_ACP_BIN", dir.path().join("no-codex"))
        .env("ADS_AGY_BIN", dir.path().join("no-agy"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ads-server with valid pepper");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    let reader_handle = thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if line.contains("[ads-rust] listening on http://") {
                let _ = tx.send(line);
                return;
            }
        }
    });

    let listening = rx.recv_timeout(Duration::from_secs(10));
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();
    assert!(
        listening.is_ok(),
        "ads-server with non-empty ADS_WEB_SESSION_PEPPER should start and listen"
    );
}

#[test]
fn rotate_credential_key_cli_migrates_v1_to_v2_and_validates_master_key_requirement() {
    let bin = env!("CARGO_BIN_EXE_ads-server");
    let dir = TempDir::new().expect("temp dir");
    let state_dir = dir.path().join("state");
    let db_path = state_dir.join("state.db");
    let db = ads_state::StateDb::open(&db_path).expect("state db");

    // Seed a legacy v1 credential encrypted with an old session pepper.
    {
        let conn = db.connect().expect("conn");
        ads_state::UpstreamCredentialStore::with_pepper("legacy-pepper-secret")
            .save(
                &conn,
                "user-1",
                &ads_state::UpstreamCredentials {
                    base_url: "https://api.example.com/v1".to_string(),
                    provider: "provider-1".to_string(),
                    api_key: "sk-cli-rotated".to_string(),
                },
                Some("provider-1"),
            )
            .expect("seed v1 credential");
    }

    // 1. Missing ADS_CREDENTIAL_MASTER_KEY fails with clear configuration error.
    let missing_out = Command::new(bin)
        .args(["rotate-credential-key"])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env_remove("ADS_CREDENTIAL_MASTER_KEY")
        .env_remove("ADS_CREDENTIAL_KEY_ID")
        .env_remove("ADS_CREDENTIAL_PREVIOUS_KEYS")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("run rotate-credential-key without master key");
    assert!(!missing_out.status.success());
    assert!(
        String::from_utf8_lossy(&missing_out.stderr).contains("ADS_CREDENTIAL_MASTER_KEY"),
        "expected ADS_CREDENTIAL_MASTER_KEY error, got: {}",
        String::from_utf8_lossy(&missing_out.stderr)
    );

    // 2. Dry-run succeeds without ADS_WEB_SESSION_PEPPER when old pepper is in PREVIOUS_KEYS.
    let dry_out = Command::new(bin)
        .args(["rotate-credential-key", "--dry-run"])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_CREDENTIAL_MASTER_KEY", "dedicated-master-v2")
        .env("ADS_CREDENTIAL_KEY_ID", "cli-key-v2")
        .env("ADS_CREDENTIAL_PREVIOUS_KEYS", "legacy-pepper-secret")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("run rotate-credential-key --dry-run");
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    assert!(
        dry_stdout.contains("DRY-RUN OK (total=1 would_rotate=1 already_active=0 target_version=2 target_key_id=cli-key-v2)"),
        "unexpected dry-run stdout: {dry_stdout}"
    );

    // 3. Apply rotation migrates v1 -> v2 atomically.
    let apply_out = Command::new(bin)
        .args(["rotate-credential-key"])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_CREDENTIAL_MASTER_KEY", "dedicated-master-v2")
        .env("ADS_CREDENTIAL_KEY_ID", "cli-key-v2")
        .env("ADS_CREDENTIAL_PREVIOUS_KEYS", "legacy-pepper-secret")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("run rotate-credential-key");
    assert!(
        apply_out.status.success(),
        "rotate-credential-key failed: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply_stdout = String::from_utf8_lossy(&apply_out.stdout);
    assert!(
        apply_stdout.contains(
            "OK (total=1 rotated=1 already_active=0 target_version=2 target_key_id=cli-key-v2)"
        ),
        "unexpected apply stdout: {apply_stdout}"
    );

    // 4. Subsequent rotation without PREVIOUS_KEYS is a no-op, and active key decrypts cleanly.
    let rerun_out = Command::new(bin)
        .args(["rotate-credential-key"])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_CREDENTIAL_MASTER_KEY", "dedicated-master-v2")
        .env("ADS_CREDENTIAL_KEY_ID", "cli-key-v2")
        .env_remove("ADS_CREDENTIAL_PREVIOUS_KEYS")
        .env("ADS_STATE_DIR", &state_dir)
        .env("ADS_STATE_DB_PATH", &db_path)
        .output()
        .expect("rerun rotate-credential-key");
    assert!(
        rerun_out.status.success(),
        "rerun failed: {}",
        String::from_utf8_lossy(&rerun_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rerun_out.stdout).contains("rotated=0 already_active=1"),
        "unexpected rerun stdout: {}",
        String::from_utf8_lossy(&rerun_out.stdout)
    );

    let conn = db.connect().expect("verify conn");
    let decrypted = ads_state::UpstreamCredentialStore::with_master_key("dedicated-master-v2")
        .with_key_id("cli-key-v2")
        .get_credentials(&conn, "user-1", Some("provider-1"))
        .expect("decrypt rotated credential")
        .expect("credential exists");
    assert_eq!(decrypted.api_key, "sk-cli-rotated");
}

#[test]
fn rotate_credential_key_cli_rejects_missing_db_and_dry_run_is_strictly_readonly() {
    let bin = env!("CARGO_BIN_EXE_ads-server");
    let dir = TempDir::new().expect("temp dir");

    // 1. Missing state.db (in a non-existent directory) fails non-zero for both --dry-run and apply
    //    without creating any directory or database file.
    let missing_dir = dir.path().join("does-not-exist");
    let missing_db = missing_dir.join("state.db");
    for args in [
        vec!["rotate-credential-key", "--dry-run"],
        vec!["rotate-credential-key"],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .env_remove("ADS_WEB_SESSION_PEPPER")
            .env("ADS_CREDENTIAL_MASTER_KEY", "dedicated-master")
            .env_remove("ADS_CREDENTIAL_KEY_ID")
            .env_remove("ADS_CREDENTIAL_PREVIOUS_KEYS")
            .env("ADS_STATE_DIR", &missing_dir)
            .env("ADS_STATE_DB_PATH", &missing_db)
            .output()
            .expect("run rotate-credential-key on missing db");
        assert!(
            !out.status.success(),
            "rotate-credential-key {args:?} must fail on missing db"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("State database not found"),
            "expected missing db error, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !missing_dir.exists() && !missing_db.exists(),
            "missing-db invocation {args:?} must not create directories or files"
        );
    }

    // 2. --dry-run on a standalone read-only copy of state.db succeeds with zero filesystem side effects.
    let source_dir = dir.path().join("source");
    let source_db_path = source_dir.join("state.db");
    let source_db = ads_state::StateDb::open(&source_db_path).expect("open source db");
    {
        let conn = source_db.connect().expect("conn");
        ads_state::UpstreamCredentialStore::with_pepper("legacy-ro-pepper")
            .save(
                &conn,
                "user-1",
                &ads_state::UpstreamCredentials {
                    base_url: "https://api.example.com/v1".to_string(),
                    provider: "provider-1".to_string(),
                    api_key: "sk-readonly-dry-run".to_string(),
                },
                Some("provider-1"),
            )
            .expect("seed v1");
        // Checkpoint and switch to DELETE mode so a standalone single-file copy is self-contained.
        conn.pragma_update(None, "journal_mode", "DELETE")
            .expect("delete journal mode");
    }

    let ro_dir = dir.path().join("readonly-copy");
    std::fs::create_dir_all(&ro_dir).expect("ro dir");
    let ro_db_path = ro_dir.join("state.db");
    std::fs::copy(&source_db_path, &ro_db_path).expect("copy db");
    let before_bytes = std::fs::read(&ro_db_path).expect("read before bytes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ro_db_path, std::fs::Permissions::from_mode(0o400))
            .expect("chmod 0400");
    }

    let dry_out = Command::new(bin)
        .args(["rotate-credential-key", "--dry-run"])
        .env_remove("ADS_WEB_SESSION_PEPPER")
        .env("ADS_CREDENTIAL_MASTER_KEY", "dedicated-master-v2")
        .env_remove("ADS_CREDENTIAL_KEY_ID")
        .env("ADS_CREDENTIAL_PREVIOUS_KEYS", "legacy-ro-pepper")
        .env("ADS_STATE_DIR", &ro_dir)
        .env("ADS_STATE_DB_PATH", &ro_db_path)
        .output()
        .expect("run dry-run on readonly db");
    assert!(
        dry_out.status.success(),
        "--dry-run on read-only DB copy failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&dry_out.stdout)
            .contains("DRY-RUN OK (total=1 would_rotate=1 already_active=0 target_version=2"),
        "unexpected dry-run stdout: {}",
        String::from_utf8_lossy(&dry_out.stdout)
    );
    assert_eq!(
        std::fs::read(&ro_db_path).expect("read after bytes"),
        before_bytes,
        "--dry-run must not modify database file bytes"
    );
    assert!(
        !ro_dir.join("state.db-wal").exists() && !ro_dir.join("state.db-shm").exists(),
        "--dry-run must not switch journal mode or create WAL/SHM files"
    );
}
