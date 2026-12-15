use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use ads_contract::time::now_unix_millis;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    SESSION_BUSY_TIMEOUT, STATE_SCHEMA_VERSION, StateError, StateResult, WORKSPACE_SCHEMA_VERSION,
    read_schema_version, retry_on_busy, table_exists,
};

pub const BACKUP_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    pub version: u32,
    pub created_at_ms: i64,
    pub databases: BackupDatabases,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupDatabases {
    pub state: BackupDatabaseEntry,
    pub workspaces: BackupDatabaseEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupDatabaseEntry {
    pub file: String,
    pub schema_version: i64,
    pub expected_schema_version: i64,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInspection {
    pub schema_version: i64,
    pub expected_schema_version: i64,
    pub integrity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn from_checks(checks: Vec<DoctorCheck>) -> Self {
        let ok = checks.iter().all(|check| check.ok);
        Self { ok, checks }
    }

    pub fn failed_count(&self) -> usize {
        self.checks.iter().filter(|check| !check.ok).count()
    }

    pub fn render_text(&self) -> String {
        let mut lines = Vec::with_capacity(self.checks.len() + 1);
        for check in &self.checks {
            let status = if check.ok { "PASS" } else { "FAIL" };
            lines.push(format!("[{status}] {}: {}", check.name, check.detail));
        }
        let total = self.checks.len();
        let failed = self.failed_count();
        if self.ok {
            lines.push(format!("Doctor OK ({total}/{total} checks passed)"));
        } else {
            lines.push(format!("Doctor FAILED ({failed}/{total} checks failed)"));
        }
        lines.join("\n")
    }

    pub fn to_pretty_json(&self) -> StateResult<String> {
        serde_json::to_string_pretty(self).map_err(|error| {
            StateError::InvalidInput(format!("Failed to serialize report: {error}"))
        })
    }
}

impl BackupManifest {
    pub fn to_pretty_json(&self) -> StateResult<String> {
        serde_json::to_string_pretty(self).map_err(|error| {
            StateError::InvalidInput(format!("Failed to serialize backup manifest: {error}"))
        })
    }
}

/// Produces consistent standalone SQLite snapshots of `state.db` and `workspaces.db`
/// using `VACUUM INTO`, verifies `PRAGMA integrity_check` and schema versions on each
/// snapshot, applies restrictive `0600` file permissions on Unix, and writes `manifest.json`.
pub fn backup_databases(
    state_db_path: &Path,
    workspaces_db_path: &Path,
    out_dir: &Path,
) -> StateResult<BackupManifest> {
    if !state_db_path.is_file() {
        return Err(StateError::InvalidInput(format!(
            "State database not found at {}; check ADS_STATE_DIR or ADS_STATE_DB_PATH",
            state_db_path.display()
        )));
    }
    if !workspaces_db_path.is_file() {
        return Err(StateError::InvalidInput(format!(
            "Workspaces database not found at {}; check ADS_STATE_DIR or ADS_DATABASE_PATH",
            workspaces_db_path.display()
        )));
    }

    let out_state = out_dir.join("state.db");
    let out_workspaces = out_dir.join("workspaces.db");
    let out_manifest = out_dir.join("manifest.json");

    // Preflight checks BEFORE creating or changing permissions on any directory.
    let out_dir_existed = match fs::symlink_metadata(out_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StateError::InvalidInput(format!(
                    "Backup destination must be a real directory: {}",
                    out_dir.display()
                )));
            }
            for target in [&out_state, &out_workspaces, &out_manifest] {
                if fs::symlink_metadata(target).is_ok() {
                    return Err(StateError::InvalidInput(format!(
                        "Backup target already exists: {}; choose an empty output directory",
                        target.display()
                    )));
                }
            }
            ensure_distinct_destination(state_db_path, &out_state)?;
            ensure_distinct_destination(workspaces_db_path, &out_workspaces)?;
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    if !out_dir_existed {
        create_private_dir_all(out_dir)?;
        for target in [&out_state, &out_workspaces, &out_manifest] {
            if fs::symlink_metadata(target).is_ok() {
                return Err(StateError::InvalidInput(format!(
                    "Backup target already exists: {}; choose an empty output directory",
                    target.display()
                )));
            }
        }
        ensure_distinct_destination(state_db_path, &out_state)?;
        ensure_distinct_destination(workspaces_db_path, &out_workspaces)?;
    }

    let state_entry =
        backup_single_database(state_db_path, &out_state, "state.db", STATE_SCHEMA_VERSION)?;
    let workspaces_entry = match backup_single_database(
        workspaces_db_path,
        &out_workspaces,
        "workspaces.db",
        WORKSPACE_SCHEMA_VERSION,
    ) {
        Ok(entry) => entry,
        Err(error) => {
            let _ = fs::remove_file(&out_state);
            return Err(error);
        }
    };

    let manifest = BackupManifest {
        version: BACKUP_MANIFEST_VERSION,
        created_at_ms: now_unix_millis(),
        databases: BackupDatabases {
            state: state_entry,
            workspaces: workspaces_entry,
        },
    };
    let manifest_json = format!("{}\n", manifest.to_pretty_json()?);
    if let Err(error) = write_private_new_file(&out_manifest, manifest_json.as_bytes()) {
        let _ = fs::remove_file(&out_state);
        let _ = fs::remove_file(&out_workspaces);
        return Err(error.into());
    }
    Ok(manifest)
}

/// Inspects an existing SQLite database in strictly read-only mode: verifies file
/// existence, `PRAGMA integrity_check`, and exact schema version match.
pub fn inspect_database_readonly(
    path: &Path,
    database: &'static str,
    expected_version: i64,
) -> Result<DatabaseInspection, String> {
    if !path.is_file() {
        return Err(format!(
            "{database} database not found at {}",
            path.display()
        ));
    }
    let result = retry_on_busy("ops.inspect_database", || {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(SESSION_BUSY_TIMEOUT)?;
        connection.pragma_update(None, "query_only", "ON")?;
        verify_integrity_check(&connection)?;
        if !table_exists(&connection, "schema_version")? {
            return Err(StateError::InvalidInput(format!(
                "{database} database is missing schema_version table"
            )));
        }
        let version = read_schema_version(&connection)?;
        Ok(version)
    });

    match result {
        Ok(found) if found < 0 => Err(format!(
            "unsupported negative schema version {found} (expected {expected_version})"
        )),
        Ok(found) if found > expected_version => Err(format!(
            "unsupported future schema version {found} (expected {expected_version})"
        )),
        Ok(found) if found < expected_version => Err(format!(
            "outdated schema version {found} (expected {expected_version}; start ads-server to migrate)"
        )),
        Ok(found) => Ok(DatabaseInspection {
            schema_version: found,
            expected_schema_version: expected_version,
            integrity: "ok".to_string(),
        }),
        Err(error) => Err(error.to_string()),
    }
}

fn backup_single_database(
    src_path: &Path,
    dst_path: &Path,
    file_name: &str,
    expected_schema_version: i64,
) -> StateResult<BackupDatabaseEntry> {
    let dst_str = dst_path.to_str().ok_or_else(|| {
        StateError::InvalidInput(format!(
            "Backup destination path is not valid UTF-8: {}",
            dst_path.display()
        ))
    })?;

    retry_on_busy("ops.vacuum_into", || {
        if fs::symlink_metadata(dst_path).is_ok() {
            return Err(StateError::InvalidInput(format!(
                "Backup target already exists: {}",
                dst_path.display()
            )));
        }
        let connection = Connection::open_with_flags(
            src_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(SESSION_BUSY_TIMEOUT)?;
        if let Err(error) = connection.execute("VACUUM INTO ?1", params![dst_str]) {
            let message = error.to_string();
            if !message.to_ascii_lowercase().contains("already exists") {
                let _ = fs::remove_file(dst_path);
            }
            return Err(StateError::Sqlite(error));
        }
        Ok(())
    })?;

    if let Err(error) = restrict_file_permissions(dst_path) {
        let _ = fs::remove_file(dst_path);
        return Err(error.into());
    }

    let inspection = match inspect_backed_up_database(dst_path, file_name) {
        Ok(version) => version,
        Err(error) => {
            let _ = fs::remove_file(dst_path);
            return Err(error);
        }
    };

    let (size_bytes, sha256) = match file_size_and_sha256(dst_path) {
        Ok(meta) => meta,
        Err(error) => {
            let _ = fs::remove_file(dst_path);
            return Err(error.into());
        }
    };

    Ok(BackupDatabaseEntry {
        file: file_name.to_string(),
        schema_version: inspection,
        expected_schema_version,
        size_bytes,
        sha256,
    })
}

fn inspect_backed_up_database(path: &Path, label: &str) -> StateResult<i64> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(SESSION_BUSY_TIMEOUT)?;
    connection.pragma_update(None, "query_only", "ON")?;
    verify_integrity_check(&connection)?;
    if !table_exists(&connection, "schema_version")? {
        return Err(StateError::InvalidInput(format!(
            "Backed-up database {label} is missing schema_version table"
        )));
    }
    read_schema_version(&connection)
}

fn verify_integrity_check(connection: &Connection) -> StateResult<()> {
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") {
        return Ok(());
    }
    let detail = rows.into_iter().take(3).collect::<Vec<_>>().join("; ");
    Err(StateError::InvalidInput(format!(
        "PRAGMA integrity_check failed: {detail}"
    )))
}

fn file_size_and_sha256(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn ensure_distinct_destination(src_path: &Path, dst_path: &Path) -> StateResult<()> {
    let src_canon = fs::canonicalize(src_path).unwrap_or_else(|_| src_path.to_path_buf());
    let dst_parent = dst_path
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let dst_resolved = dst_parent.join(
        dst_path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("")),
    );
    if src_canon == dst_resolved {
        return Err(StateError::InvalidInput(format!(
            "Backup destination cannot match source database path: {}",
            src_path.display()
        )));
    }
    Ok(())
}

fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_new_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let write_result = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    if let Err(error) = restrict_file_permissions(path) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn restrict_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
