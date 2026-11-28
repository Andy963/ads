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
        .args(["init-admin", "--username", "admin", "--password", "secret123"])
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
