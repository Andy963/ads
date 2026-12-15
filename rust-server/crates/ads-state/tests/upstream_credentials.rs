use std::fs;
use std::path::Path;

use ads_state::{
    StateDb, UpstreamCredentialStore, UpstreamCredentials, normalize_upstream_base_url,
};
use rusqlite::Connection;
use serde_json::Value;

fn memory_db() -> Connection {
    let connection = Connection::open_in_memory().expect("memory db");
    connection
        .execute_batch(
            "CREATE TABLE kv_state (
               namespace TEXT NOT NULL,
               key TEXT NOT NULL,
               value TEXT NOT NULL,
               updated_at INTEGER NOT NULL,
               PRIMARY KEY(namespace, key)
             );",
        )
        .expect("kv_state");
    connection
}

#[test]
fn decrypts_a_typescript_credential_envelope() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../contracts/state/upstream-credential-vector.json"
    ))
    .expect("vector");
    let connection = memory_db();
    connection
        .execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                "web_upstream_credentials",
                vector["record_key"].as_str().expect("record key"),
                vector["envelope"].to_string(),
                1
            ],
        )
        .expect("insert");

    let store = UpstreamCredentialStore::with_pepper(
        vector["pepper"].as_str().expect("pepper").to_string(),
    );
    let credentials = store
        .get_credentials(
            &connection,
            vector["owner"].as_str().expect("owner"),
            vector["profile"].as_str(),
        )
        .expect("decrypt")
        .expect("credentials");
    assert_eq!(credentials.base_url, "https://api.example.com/v1");
    assert_eq!(credentials.provider, "provider-fixture");
    assert_eq!(credentials.api_key, "fixture-api-key");
}

#[test]
fn saves_profile_bound_credentials_and_reads_metadata() {
    let connection = memory_db();
    let store = UpstreamCredentialStore::with_pepper("test-pepper");
    store
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://API.Example.com/v1/chat/completions".to_string(),
                provider: "provider-1".to_string(),
                api_key: "  secret-key  ".to_string(),
            },
            Some("provider-1"),
        )
        .expect("save");

    let metadata = store
        .get_metadata(&connection, "owner-1", Some("provider-1"))
        .expect("metadata")
        .expect("exists");
    assert_eq!(metadata.base_url, "https://api.example.com/v1");
    assert!(metadata.has_api_key);

    let credentials = store
        .get_credentials(&connection, "owner-1", Some("provider-1"))
        .expect("credentials")
        .expect("exists");
    assert_eq!(credentials.api_key, "secret-key");
    assert!(
        store
            .get_credentials(&connection, "owner-1", Some("other-profile"))
            .expect("other profile")
            .is_none()
    );
}

#[test]
fn rejects_credentials_moved_to_another_profile() {
    let connection = memory_db();
    let store = UpstreamCredentialStore::with_pepper("test-pepper");
    store
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "provider-1".to_string(),
                api_key: "secret-key".to_string(),
            },
            Some("profile-a"),
        )
        .expect("save");
    let value: String = connection
        .query_row("SELECT value FROM kv_state", [], |row| row.get(0))
        .expect("value");
    connection
        .execute(
            "INSERT INTO kv_state (namespace, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                "web_upstream_credentials",
                "owner-1\u{0}profile:profile-b",
                value,
                1
            ],
        )
        .expect("moved record");

    let error = store
        .get_credentials(&connection, "owner-1", Some("profile-b"))
        .expect_err("profile is authenticated");
    assert!(
        error
            .to_string()
            .contains("Saved upstream credentials cannot be decrypted")
    );
}

#[test]
fn creates_a_private_key_file_when_no_pepper_is_configured() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let connection = db.connect().expect("connection");
    let store = UpstreamCredentialStore::for_state_db(db.path());
    store
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "provider-1".to_string(),
                api_key: "secret-key".to_string(),
            },
            None,
        )
        .expect("save");

    let key_path = directory.path().join("upstream-credentials.key");
    assert_eq!(fs::read(&key_path).expect("key").len(), 32);
    assert_private_file(&key_path);
    assert_private_file(&directory.path().join("state.db"));
}

#[test]
fn writes_v2_envelope_with_key_id_and_rejects_tampered_key_id_or_version() {
    let connection = memory_db();
    let auto_store = UpstreamCredentialStore::with_master_key("master-secret-1");
    let expected_auto_kid = auto_store
        .active_key_id()
        .expect("active key id")
        .expect("v2 key id");
    assert!(expected_auto_kid.starts_with("k-"));
    assert_eq!(expected_auto_kid.len(), 18);

    auto_store
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "provider-1".to_string(),
                api_key: "sk-auto-v2".to_string(),
            },
            Some("provider-1"),
        )
        .expect("save auto v2");

    let raw_json: String = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials' AND key = ?1",
            rusqlite::params!["owner-1\u{0}profile:provider-1"],
            |row| row.get(0),
        )
        .expect("stored envelope");
    let mut envelope: Value = serde_json::from_str(&raw_json).expect("envelope json");
    assert_eq!(envelope["version"], Value::from(2));
    assert_eq!(envelope["keyId"], Value::String(expected_auto_kid.clone()));

    let decrypted = auto_store
        .get_credentials(&connection, "owner-1", Some("provider-1"))
        .expect("decrypt v2")
        .expect("exists");
    assert_eq!(decrypted.api_key, "sk-auto-v2");

    // Tampering keyId must fail AES-GCM AAD verification.
    envelope["keyId"] = Value::String("k-tampered00000000".to_string());
    connection
        .execute(
            "UPDATE kv_state SET value = ?1 WHERE namespace = 'web_upstream_credentials' AND key = ?2",
            rusqlite::params![envelope.to_string(), "owner-1\u{0}profile:provider-1"],
        )
        .expect("tamper keyId");
    let tamper_err = auto_store
        .get_credentials(&connection, "owner-1", Some("provider-1"))
        .expect_err("tampered keyId must fail");
    assert!(
        tamper_err
            .to_string()
            .contains("Saved upstream credentials cannot be decrypted")
    );

    // Downgrading version from 2 to 1 with keyId removed must also fail AAD verification.
    envelope["version"] = Value::from(1);
    envelope.as_object_mut().expect("obj").remove("keyId");
    connection
        .execute(
            "UPDATE kv_state SET value = ?1 WHERE namespace = 'web_upstream_credentials' AND key = ?2",
            rusqlite::params![envelope.to_string(), "owner-1\u{0}profile:provider-1"],
        )
        .expect("downgrade version");
    let downgrade_err = auto_store
        .get_credentials(&connection, "owner-1", Some("provider-1"))
        .expect_err("downgraded version must fail");
    assert!(
        downgrade_err
            .to_string()
            .contains("Saved upstream credentials cannot be decrypted")
    );

    // Custom key_id is persisted and authenticated.
    let custom_store =
        UpstreamCredentialStore::with_master_key("master-secret-2").with_key_id("prod-2026-q4");
    custom_store
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "provider-2".to_string(),
                api_key: "sk-custom-v2".to_string(),
            },
            Some("provider-2"),
        )
        .expect("save custom v2");
    let custom_raw: String = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials' AND key = ?1",
            rusqlite::params!["owner-1\u{0}profile:provider-2"],
            |row| row.get(0),
        )
        .expect("stored custom envelope");
    let custom_env: Value = serde_json::from_str(&custom_raw).expect("custom json");
    assert_eq!(custom_env["version"], Value::from(2));
    assert_eq!(
        custom_env["keyId"],
        Value::String("prod-2026-q4".to_string())
    );
    assert_eq!(
        custom_store
            .get_credentials(&connection, "owner-1", Some("provider-2"))
            .expect("decrypt custom")
            .expect("exists")
            .api_key,
        "sk-custom-v2"
    );
}

#[test]
fn decrypts_v1_and_v2_envelopes_via_multi_key_fallback_and_fails_cleanly_without_matching_key() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db_path = directory.path().join("state.db");
    let db = StateDb::open(&db_path).expect("state db");
    let connection = db.connect().expect("connection");

    // 1. Legacy v1 envelope encrypted under old session pepper.
    UpstreamCredentialStore::with_pepper("legacy-pepper-v1")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://legacy.example.com/v1".to_string(),
                provider: "legacy".to_string(),
                api_key: "sk-from-pepper".to_string(),
            },
            Some("legacy"),
        )
        .expect("save v1 pepper");

    // 2. Legacy v1 envelope encrypted under private key file.
    let key_file = directory.path().join("upstream-credentials.key");
    UpstreamCredentialStore::with_key_file(&key_file)
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://keyfile.example.com/v1".to_string(),
                provider: "keyfile".to_string(),
                api_key: "sk-from-keyfile".to_string(),
            },
            Some("keyfile"),
        )
        .expect("save v1 keyfile");

    // 3. v2 envelope encrypted under previous master key with custom keyId.
    UpstreamCredentialStore::with_master_key("old-master-key")
        .with_key_id("old-custom-kid")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://prev.example.com/v1".to_string(),
                provider: "prev".to_string(),
                api_key: "sk-from-old-master".to_string(),
            },
            Some("prev"),
        )
        .expect("save v2 previous");

    // New decoupled keyring with rotated session pepper + previous keys reads all three.
    let keyring = UpstreamCredentialStore::with_master_key("new-master-key")
        .with_key_id("new-kid")
        .with_previous_keys(["old-master-key", "legacy-pepper-v1"])
        .with_legacy_pepper("rotated-new-session-pepper")
        .with_db_path(&db_path);

    assert_eq!(
        keyring
            .get_credentials(&connection, "owner-1", Some("legacy"))
            .expect("decrypt legacy v1")
            .expect("exists")
            .api_key,
        "sk-from-pepper"
    );
    assert_eq!(
        keyring
            .get_credentials(&connection, "owner-1", Some("keyfile"))
            .expect("decrypt keyfile v1")
            .expect("exists")
            .api_key,
        "sk-from-keyfile"
    );
    assert_eq!(
        keyring
            .get_credentials(&connection, "owner-1", Some("prev"))
            .expect("decrypt previous v2")
            .expect("exists")
            .api_key,
        "sk-from-old-master"
    );

    // Without matching key in keyring, decryption fails cleanly.
    let unrelated = UpstreamCredentialStore::with_master_key("unrelated-master");
    for profile in ["legacy", "keyfile", "prev"] {
        let error = unrelated
            .get_credentials(&connection, "owner-1", Some(profile))
            .expect_err("unrelated key must fail cleanly");
        assert!(
            error
                .to_string()
                .contains("Saved upstream credentials cannot be decrypted"),
            "profile={profile}: {error}"
        );
    }
}

#[test]
fn rotates_v1_and_v2_credentials_atomically_with_dry_run_and_rollback_on_failure() {
    let directory = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(directory.path().join("state.db")).expect("state db");
    let mut connection = db.connect().expect("connection");

    // Seed one legacy v1 pepper record, one previous v2 record, and one already-active v2 record.
    UpstreamCredentialStore::with_pepper("old-pepper")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://one.example.com/v1".to_string(),
                provider: "p1".to_string(),
                api_key: "sk-one".to_string(),
            },
            Some("p1"),
        )
        .expect("seed p1");
    UpstreamCredentialStore::with_master_key("master-v1")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://two.example.com/v1".to_string(),
                provider: "p2".to_string(),
                api_key: "sk-two".to_string(),
            },
            Some("p2"),
        )
        .expect("seed p2");

    let active_only = UpstreamCredentialStore::with_master_key("master-v2").with_key_id("k-v2");
    active_only
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://three.example.com/v1".to_string(),
                provider: "p3".to_string(),
                api_key: "sk-three".to_string(),
            },
            Some("p3"),
        )
        .expect("seed p3");

    let rotating_store = UpstreamCredentialStore::with_master_key("master-v2")
        .with_key_id("k-v2")
        .with_previous_keys(["master-v1", "old-pepper"]);

    // 1. Dry-run reports exact counts without modifying persisted rows.
    let p1_key = "owner-1\u{0}profile:p1";
    let before_p1: String = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials' AND key = ?1",
            rusqlite::params![p1_key],
            |row| row.get(0),
        )
        .expect("p1 before");
    let dry_report = rotating_store
        .rotate_all(&mut connection, true)
        .expect("dry run");
    assert_eq!(dry_report.total, 3);
    assert_eq!(dry_report.rotated, 2);
    assert_eq!(dry_report.skipped_already_active, 1);
    assert_eq!(dry_report.target_version, 2);
    assert_eq!(dry_report.target_key_id.as_deref(), Some("k-v2"));
    assert!(dry_report.dry_run);
    let after_dry_p1: String = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials' AND key = ?1",
            rusqlite::params![p1_key],
            |row| row.get(0),
        )
        .expect("p1 after dry run");
    assert_eq!(before_p1, after_dry_p1, "dry-run must not modify rows");

    // 2. If any record cannot be decrypted, rotation rolls back atomically with zero partial writes.
    UpstreamCredentialStore::with_master_key("missing-secret")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://four.example.com/v1".to_string(),
                provider: "p4".to_string(),
                api_key: "sk-four".to_string(),
            },
            Some("p4"),
        )
        .expect("seed unrecoverable p4");
    let failed = rotating_store
        .rotate_all(&mut connection, false)
        .expect_err("unrecoverable record must abort rotation");
    assert!(
        failed
            .to_string()
            .contains("Saved upstream credentials cannot be decrypted")
    );
    let after_abort_p1: String = connection
        .query_row(
            "SELECT value FROM kv_state WHERE namespace = 'web_upstream_credentials' AND key = ?1",
            rusqlite::params![p1_key],
            |row| row.get(0),
        )
        .expect("p1 after abort");
    assert_eq!(
        before_p1, after_abort_p1,
        "aborted rotation must roll back all earlier row updates"
    );

    // Remove the unrecoverable row and execute real rotation.
    assert!(
        active_only
            .delete(&connection, "owner-1", Some("p4"))
            .expect("delete p4")
    );
    let report = rotating_store
        .rotate_all(&mut connection, false)
        .expect("real rotation");
    assert_eq!(report.total, 3);
    assert_eq!(report.rotated, 2);
    assert_eq!(report.skipped_already_active, 1);
    assert!(!report.dry_run);

    // After rotation, active-only store (without previous keys or pepper) decrypts every record.
    for (profile, expected_key) in [("p1", "sk-one"), ("p2", "sk-two"), ("p3", "sk-three")] {
        let creds = active_only
            .get_credentials(&connection, "owner-1", Some(profile))
            .expect("decrypt post-rotation")
            .expect("exists");
        assert_eq!(creds.api_key, expected_key);
    }

    // Re-running rotation is idempotent (0 rotated, 3 skipped).
    let second = active_only
        .rotate_all(&mut connection, false)
        .expect("idempotent second rotation");
    assert_eq!(second.total, 3);
    assert_eq!(second.rotated, 0);
    assert_eq!(second.skipped_already_active, 3);
}

#[test]
fn rejects_invalid_or_orphaned_credential_key_id() {
    let invalid = UpstreamCredentialStore::with_master_key("master").with_key_id("bad key!");
    assert!(invalid.validate_configuration().is_err());

    let orphaned = UpstreamCredentialStore::with_pepper("pepper").with_key_id("valid-id");
    assert!(orphaned.validate_configuration().is_err());
}

#[test]
fn corrupt_or_non_private_key_file_does_not_block_pepper_or_master_key_v1_decryption_and_rotation()
{
    let directory = tempfile::tempdir().expect("temp dir");
    let db_path = directory.path().join("state.db");
    let db = StateDb::open(&db_path).expect("state db");
    let mut connection = db.connect().expect("connection");

    // Seed a v1 credential encrypted under ADS_WEB_SESSION_PEPPER.
    UpstreamCredentialStore::with_pepper("legacy-pepper-ok")
        .save(
            &connection,
            "owner-1",
            &UpstreamCredentials {
                base_url: "https://api.example.com/v1".to_string(),
                provider: "provider-1".to_string(),
                api_key: "sk-survives-bad-keyfile".to_string(),
            },
            Some("provider-1"),
        )
        .expect("seed v1 pepper credential");

    // Place a truncated, world-readable leftover upstream-credentials.key beside state.db.
    let bad_key_file = directory.path().join("upstream-credentials.key");
    fs::write(&bad_key_file, b"short-corrupt-key").expect("write bad key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bad_key_file, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    }

    // Pepper-configured store with db_path still decrypts v1 without touching bad_key_file.
    let pepper_store =
        UpstreamCredentialStore::with_pepper("legacy-pepper-ok").with_db_path(&db_path);
    assert_eq!(
        pepper_store
            .get_credentials(&connection, "owner-1", Some("provider-1"))
            .expect("decrypt with pepper despite bad key file")
            .expect("exists")
            .api_key,
        "sk-survives-bad-keyfile"
    );

    // Master-key store with previous pepper also decrypts and rotates cleanly without touching bad_key_file.
    let rotating_store = UpstreamCredentialStore::with_master_key("new-master-secret")
        .with_previous_keys(["legacy-pepper-ok"])
        .with_db_path(&db_path);
    let report = rotating_store
        .rotate_all(&mut connection, false)
        .expect("rotate despite bad key file");
    assert_eq!(report.total, 1);
    assert_eq!(report.rotated, 1);
    assert_eq!(
        rotating_store
            .get_credentials(&connection, "owner-1", Some("provider-1"))
            .expect("decrypt post-rotation")
            .expect("exists")
            .api_key,
        "sk-survives-bad-keyfile"
    );
}

#[test]
fn normalizes_upstream_urls_like_node() {
    let cases = [
        ("api.example.com", "https://api.example.com/v1"),
        ("https://api.example.com/", "https://api.example.com/v1"),
        (
            "https://api.example.com/v1/chat/completions?x=1#fragment",
            "https://api.example.com/v1",
        ),
        ("//api.example.com/models", "https://api.example.com/v1"),
        ("http://localhost:8000", "http://localhost:8000/v1"),
    ];
    for (input, expected) in cases {
        assert_eq!(
            normalize_upstream_base_url(input).expect("normalize"),
            expected,
            "{input}"
        );
    }
    for (input, message) in [
        ("", "Upstream base URL is required"),
        (
            "ftp://example.com",
            "Upstream base URL must use HTTP or HTTPS",
        ),
        (
            "https://user:pass@example.com",
            "Upstream base URL must not contain credentials",
        ),
    ] {
        let error = normalize_upstream_base_url(input).expect_err("invalid");
        assert!(error.to_string().contains(message), "{input}: {error}");
    }
}

#[cfg(unix)]
fn assert_private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o077, 0, "{} must be private", path.display());
}
