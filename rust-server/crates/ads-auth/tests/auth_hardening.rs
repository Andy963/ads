use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ads_auth::{
    AuthConfig, AuthConfigError, AuthService, DEFAULT_LOGIN_MAX_CONCURRENCY, DUMMY_SCRYPT_HASH,
    LoginOutcome, RequestMetadata, hash_password_scrypt, hash_session_token,
    verify_password_scrypt,
};
use ads_contract::auth::LoginRequest;
use ads_state::{StateDb, insert_user, lookup_session_by_token_hash};
use tempfile::TempDir;

fn setup_db_with_active_and_disabled_users() -> (StateDb, TempDir, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = StateDb::open(dir.path().join("state.db")).expect("state db");
    let active_hash = hash_password_scrypt("correct-password");
    let disabled_hash = hash_password_scrypt("disabled-password");
    insert_user(&db, "user-active", "active", &active_hash, 1_700_000_000).expect("active user");
    insert_user(
        &db,
        "user-disabled",
        "disabled",
        &disabled_hash,
        1_700_000_000,
    )
    .expect("disabled user");
    {
        let conn = db.connect().expect("conn");
        conn.execute(
            "UPDATE web_users SET disabled_at = 1700000005 WHERE id = 'user-disabled'",
            [],
        )
        .expect("disable user");
    }
    (db, dir, active_hash)
}

#[test]
fn missing_disabled_and_wrong_password_each_perform_one_equivalent_scrypt_verification() {
    let (db, _dir, active_hash) = setup_db_with_active_and_disabled_users();
    let recorded_hashes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_for_verifier = Arc::clone(&recorded_hashes);

    let auth = AuthService::new(
        db,
        AuthConfig {
            session_pepper: "test-pepper".to_string(),
            login_max_attempts: 20,
            ..AuthConfig::default()
        },
    )
    .with_password_verifier(Arc::new(move |password, stored_hash| {
        recorded_for_verifier
            .lock()
            .expect("recorded hashes lock")
            .push(stored_hash.to_string());
        verify_password_scrypt(password, stored_hash)
    }));

    // 1. Existing active user with wrong password
    let wrong_pw = auth
        .login_at(
            &LoginRequest {
                username: "active".to_string(),
                password: "wrong-password".to_string(),
            },
            &RequestMetadata::default(),
            1_700_000_100,
        )
        .expect("wrong password login");
    assert!(matches!(wrong_pw, LoginOutcome::Unauthorized));

    // 2. Missing user
    let missing_user = auth
        .login_at(
            &LoginRequest {
                username: "does-not-exist".to_string(),
                password: "any-password".to_string(),
            },
            &RequestMetadata::default(),
            1_700_000_101,
        )
        .expect("missing user login");
    assert!(matches!(missing_user, LoginOutcome::Unauthorized));

    // 3. Disabled user (even with their real password)
    let disabled_user = auth
        .login_at(
            &LoginRequest {
                username: "disabled".to_string(),
                password: "disabled-password".to_string(),
            },
            &RequestMetadata::default(),
            1_700_000_102,
        )
        .expect("disabled user login");
    assert!(matches!(disabled_user, LoginOutcome::Unauthorized));

    let hashes = recorded_hashes.lock().expect("recorded hashes lock");
    assert_eq!(
        hashes.len(),
        3,
        "expected exactly one verification per attempt"
    );
    assert_eq!(hashes[0], active_hash);
    assert_eq!(hashes[1], DUMMY_SCRYPT_HASH);
    assert_eq!(hashes[2], DUMMY_SCRYPT_HASH);
}

#[test]
fn instrumented_verifier_proves_simultaneous_scrypt_calls_never_exceed_configured_limit() {
    let (db, _dir, _) = setup_db_with_active_and_disabled_users();
    let active_calls = Arc::new(AtomicUsize::new(0));
    let peak_calls = Arc::new(AtomicUsize::new(0));
    let total_calls = Arc::new(AtomicUsize::new(0));

    let active_h = Arc::clone(&active_calls);
    let peak_h = Arc::clone(&peak_calls);
    let total_h = Arc::clone(&total_calls);

    let max_concurrency = 2usize;
    let auth = Arc::new(
        AuthService::new(
            db,
            AuthConfig {
                session_pepper: "test-pepper".to_string(),
                login_max_attempts: 20,
                login_max_concurrency: max_concurrency,
                ..AuthConfig::default()
            },
        )
        .with_password_verifier(Arc::new(move |_password, _stored_hash| {
            let current = active_h.fetch_add(1, Ordering::AcqRel) + 1;
            total_h.fetch_add(1, Ordering::AcqRel);
            peak_h.fetch_max(current, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(45));
            active_h.fetch_sub(1, Ordering::AcqRel);
            false
        })),
    );

    let burst = 8usize;
    let start_barrier = Arc::new(Barrier::new(burst));
    let mut handles = Vec::with_capacity(burst);
    for idx in 0..burst {
        let auth = Arc::clone(&auth);
        let barrier = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            auth.login_at(
                &LoginRequest {
                    username: format!("missing-user-{idx}"),
                    password: "wrong".to_string(),
                },
                &RequestMetadata {
                    ip: Some(format!("10.0.0.{}", idx + 1)),
                    user_agent: None,
                },
                1_700_000_200,
            )
            .expect("login burst call")
        }));
    }

    for handle in handles {
        let outcome = handle.join().expect("thread join");
        assert!(matches!(outcome, LoginOutcome::Unauthorized));
    }

    assert_eq!(total_calls.load(Ordering::Acquire), burst);
    assert_eq!(active_calls.load(Ordering::Acquire), 0);
    let observed_peak = peak_calls.load(Ordering::Acquire);
    assert!(
        observed_peak <= max_concurrency,
        "observed peak concurrency {observed_peak} exceeded configured limit {max_concurrency}"
    );
    assert_eq!(
        observed_peak, max_concurrency,
        "expected concurrency to reach configured limit {max_concurrency} under burst"
    );
}

#[test]
fn rate_limit_reservation_blocks_concurrent_burst_beyond_max_attempts_before_scrypt() {
    let (db, _dir, _) = setup_db_with_active_and_disabled_users();
    let total_calls = Arc::new(AtomicUsize::new(0));
    let total_h = Arc::clone(&total_calls);

    let auth = Arc::new(
        AuthService::new(
            db,
            AuthConfig {
                session_pepper: "test-pepper".to_string(),
                login_max_attempts: 2,
                login_base_lockout: Duration::from_secs(60),
                login_max_concurrency: 4,
                ..AuthConfig::default()
            },
        )
        .with_password_verifier(Arc::new(move |_password, _stored_hash| {
            total_h.fetch_add(1, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(60));
            false
        })),
    );

    let burst = 6usize;
    let start_barrier = Arc::new(Barrier::new(burst));
    let mut handles = Vec::with_capacity(burst);
    for _ in 0..burst {
        let auth = Arc::clone(&auth);
        let barrier = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            auth.login_at(
                &LoginRequest {
                    username: "active".to_string(),
                    password: "wrong".to_string(),
                },
                &RequestMetadata {
                    ip: Some("198.51.100.10".to_string()),
                    user_agent: None,
                },
                1_700_000_300,
            )
            .expect("login call")
        }));
    }

    let mut unauthorized_count = 0usize;
    let mut locked_count = 0usize;
    for handle in handles {
        match handle.join().expect("thread join") {
            LoginOutcome::Unauthorized => unauthorized_count += 1,
            LoginOutcome::Locked { .. } => locked_count += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    assert_eq!(unauthorized_count, 2);
    assert_eq!(locked_count, burst - 2);
    assert_eq!(
        total_calls.load(Ordering::Acquire),
        2,
        "concurrent burst past max_attempts must not enter scrypt"
    );
}

#[test]
fn server_config_requires_non_empty_session_pepper_and_pepper_changes_session_hash() {
    assert_eq!(DEFAULT_LOGIN_MAX_CONCURRENCY, 4);
    assert_eq!(
        AuthConfig::default().login_max_concurrency,
        DEFAULT_LOGIN_MAX_CONCURRENCY
    );

    let empty_cfg = AuthConfig {
        session_pepper: String::new(),
        ..AuthConfig::default()
    };
    assert_eq!(
        empty_cfg.validate_for_server(),
        Err(AuthConfigError::MissingSessionPepper)
    );

    let blank_cfg = AuthConfig {
        session_pepper: "   \t\n ".to_string(),
        ..AuthConfig::default()
    };
    assert_eq!(
        blank_cfg.validate_for_server(),
        Err(AuthConfigError::MissingSessionPepper)
    );

    let valid_cfg = AuthConfig {
        session_pepper: "super-secret-pepper".to_string(),
        ..AuthConfig::default()
    };
    assert_eq!(valid_cfg.validate_for_server(), Ok(()));

    let sample_token = "sample-session-token-value";
    let unpeppered = hash_session_token(sample_token, "");
    let peppered = hash_session_token(sample_token, &valid_cfg.session_pepper);
    assert_ne!(
        peppered, unpeppered,
        "non-empty session pepper must produce a different session token hash than empty pepper"
    );
    assert_ne!(
        peppered,
        hash_session_token(sample_token, "different-pepper"),
        "changing session pepper must invalidate previous session token hashes"
    );
}

#[test]
fn authenticate_token_throttles_redundant_session_touches_within_window() {
    let (db, _dir, _active_hash) = setup_db_with_active_and_disabled_users();
    let config = AuthConfig {
        session_pepper: "throttle-test-pepper".to_string(),
        ..AuthConfig::default()
    };
    let auth = AuthService::new(db.clone(), config);
    let metadata = RequestMetadata {
        ip: Some("198.51.100.42".to_string()),
        user_agent: Some("ads-test-agent/1.0".to_string()),
    };

    let token = match auth
        .login_at(
            &LoginRequest {
                username: "active".to_string(),
                password: "correct-password".to_string(),
            },
            &metadata,
            1_700_001_000,
        )
        .expect("login")
    {
        LoginOutcome::Success { token, .. } => token,
        other => panic!("expected successful login, got {other:?}"),
    };
    let token_hash = hash_session_token(&token, "throttle-test-pepper");

    // Hold a SQLite write lock while authenticating within the 60s touch window with unchanged metadata.
    // Because touch_session is throttled, authentication stays read-only and returns immediately.
    let writer = db.connect().expect("writer conn");
    writer.execute_batch("BEGIN IMMEDIATE").expect("write lock");
    let started = Instant::now();
    let authed = auth
        .authenticate_at(&token, &metadata, 1_700_001_030)
        .expect("throttled auth")
        .expect("valid session");
    assert_eq!(authed.user.username, "active");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "throttled authenticate_at must not block on SQLite write lock"
    );
    writer.execute_batch("ROLLBACK").expect("release lock");

    let stored = lookup_session_by_token_hash(&db, &token_hash)
        .expect("lookup")
        .expect("session row");
    assert_eq!(stored.last_seen_at, Some(1_700_001_000));

    // Past the 60s window, last_seen_at is persisted.
    auth.authenticate_at(&token, &metadata, 1_700_001_061)
        .expect("auth past window")
        .expect("valid session");
    let stored = lookup_session_by_token_hash(&db, &token_hash)
        .expect("lookup")
        .expect("session row");
    assert_eq!(stored.last_seen_at, Some(1_700_001_061));

    // Metadata change (e.g. client IP change) persists immediately even within the 60s window.
    let changed_ip = RequestMetadata {
        ip: Some("198.51.100.99".to_string()),
        user_agent: metadata.user_agent.clone(),
    };
    auth.authenticate_at(&token, &changed_ip, 1_700_001_065)
        .expect("auth with changed ip")
        .expect("valid session");
    let stored = lookup_session_by_token_hash(&db, &token_hash)
        .expect("lookup")
        .expect("session row");
    assert_eq!(stored.last_seen_at, Some(1_700_001_065));
    assert_eq!(stored.last_seen_ip.as_deref(), Some("198.51.100.99"));

    // Sliding-session expiry refresh bypasses the 60s throttle immediately.
    let sliding_auth = AuthService::new(
        db.clone(),
        AuthConfig {
            session_pepper: "throttle-test-pepper".to_string(),
            sliding_sessions: true,
            session_ttl_seconds: 3_600,
            ..AuthConfig::default()
        },
    );
    let sliding_token = match sliding_auth
        .login_at(
            &LoginRequest {
                username: "active".to_string(),
                password: "correct-password".to_string(),
            },
            &metadata,
            1_700_002_000,
        )
        .expect("sliding login")
    {
        LoginOutcome::Success { token, .. } => token,
        other => panic!("expected successful login, got {other:?}"),
    };
    let sliding_hash = hash_session_token(&sliding_token, "throttle-test-pepper");
    // Touch just before half-TTL (at +1750s, expires at +3600s -> 1850s remaining > 1800s half-TTL).
    let pre_half = sliding_auth
        .authenticate_at(&sliding_token, &metadata, 1_700_003_750)
        .expect("pre-half sliding auth")
        .expect("valid sliding session");
    assert_eq!(pre_half.refresh_expires_at, None);
    // 55s later (< 60s throttle window!), remaining TTL is 1795s < 1800s half-TTL, so
    // sliding refresh triggers and must bypass the 60s touch throttle immediately.
    let refreshed = sliding_auth
        .authenticate_at(&sliding_token, &metadata, 1_700_003_805)
        .expect("sliding refresh auth")
        .expect("valid sliding session");
    assert_eq!(refreshed.refresh_expires_at, Some(1_700_007_405));
    let stored = lookup_session_by_token_hash(&db, &sliding_hash)
        .expect("lookup sliding")
        .expect("sliding row");
    assert_eq!(stored.last_seen_at, Some(1_700_003_805));
    assert_eq!(stored.expires_at, 1_700_007_405);
}
