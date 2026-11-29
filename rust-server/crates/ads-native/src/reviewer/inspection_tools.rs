use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ads_reviewer::{ReviewTestReport, ReviewVerificationReport};
use globset::Glob;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::{
    Cancellation, NativeError, NativeResult, NativeToolCall, NativeToolDefinition,
    NativeToolFunctionDefinition,
};

const MAX_OUTPUT: usize = 8_000;
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_FILE_LINES: usize = 200;
const SEARCH_PAGE_CHARS: usize = 1_000;
const DIFF_PAGE_CHARS: usize = 7_000;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ARGUMENT_UNITS: usize = 4_096;
const MAX_VERIFICATION_COMMANDS: usize = 8;
const MAX_VERIFICATION_OUTPUT: usize = 6_000;
const MAX_VERIFICATION_TOOL_OUTPUT: usize = 512;
const MAX_VERIFICATION_COMMAND_UNITS: usize = 1_024;
const MAX_VERIFICATION_SOURCE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_VERIFICATION_TREE_BYTES: usize = 32 * 1024 * 1024;
const MAX_VERIFICATION_CPU_SECONDS: u64 = 30 * 60;
// 64 GiB virtual address space cap (RLIMIT_AS): allows runtimes that reserve large PROT_NONE
// virtual guard cages (such as Node/V8 WebAssembly for Vite/Vitest, Rust/LLVM, and Go) to run
// while keeping virtual address space bounded.
const MAX_VERIFICATION_ADDRESS_SPACE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_VERIFICATION_PROCESS_COUNT: u64 = 512;
const MAX_VERIFICATION_FILE_BYTES: u64 = 1024 * 1024 * 1024;
const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);
const VERIFICATION_STARTED_MARKER: &str = "ADS_VERIFICATION_STARTED";
const VERIFICATION_BOOTSTRAP: &str = "set -eu; executable_path=$(command -v \"$1\" 2>/dev/null) || exit 127; case \"$executable_path\" in /*) ;; *) exit 127 ;; esac; printf '%s\\n' 'ADS_VERIFICATION_STARTED'; exec \"$@\"";
const LINKABLE_DEPENDENCY_DIRS: &[&str] = &["node_modules", ".venv", "venv"];
const EPHEMERAL_NODE_MODULES_ENTRIES: &[&str] =
    &[".vite", ".cache", ".tmp", ".eslintcache", ".turbo"];
#[cfg(unix)]
const MAX_DEPENDENCY_SCAN_ENTRIES: usize = 500_000;
#[cfg(unix)]
const MAX_DEPENDENCY_DIR_DEPTH: usize = 64;

#[derive(Debug, Clone)]
struct VerificationPrograms {
    resource_limiter: PathBuf,
}

impl Default for VerificationPrograms {
    fn default() -> Self {
        Self {
            resource_limiter: PathBuf::from("prlimit"),
        }
    }
}

const SNAPSHOT_UNAVAILABLE: &str = "Inspection snapshot unavailable: Git could not read the reviewed commit within its size/time limits. Do not assume omitted evidence is safe; return INCOMPLETE.";

#[derive(Debug, Clone)]
struct SnapshotEntry {
    file: String,
    object: String,
    size: usize,
}

#[derive(Debug)]
struct VerificationFile {
    path: PathBuf,
    object: String,
    size: u64,
    mode: String,
}

#[derive(Debug)]
struct VerificationWorkspace {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    linked_dependency_dirs: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct ReviewerInspectionTools {
    workspace: PathBuf,
    commit: String,
    cancellation: Cancellation,
    diff: Option<String>,
    entries: Option<Vec<SnapshotEntry>>,
    diff_read_through: usize,
    snapshot_unavailable: bool,
    verification_workspace: Option<VerificationWorkspace>,
    verification_report: Arc<Mutex<ReviewVerificationReport>>,
    verification_unavailable: bool,
    verification_programs: VerificationPrograms,
}

impl ReviewerInspectionTools {
    pub fn new(
        workspace: impl Into<PathBuf>,
        commit: impl Into<String>,
        cancellation: Cancellation,
        diff: Option<String>,
    ) -> NativeResult<Self> {
        let commit = commit.into();
        if !commit_hash_regex().is_match(&commit) {
            return Err(NativeError::Configuration(
                "Reviewer inspection requires an exact commit hash.".to_string(),
            ));
        }
        Ok(Self {
            workspace: workspace.into(),
            commit,
            cancellation,
            diff,
            entries: None,
            diff_read_through: 0,
            snapshot_unavailable: false,
            verification_workspace: None,
            verification_report: Arc::new(Mutex::new(ReviewVerificationReport::default())),
            verification_unavailable: false,
            verification_programs: VerificationPrograms::default(),
        })
    }

    pub fn with_verification_report(
        mut self,
        report: Arc<Mutex<ReviewVerificationReport>>,
    ) -> Self {
        self.verification_report = report;
        self
    }

    pub fn verification_report(&self) -> ReviewVerificationReport {
        self.verification_report
            .lock()
            .expect("verification report lock")
            .clone()
    }

    pub fn has_unavailable_verification(&self) -> bool {
        self.verification_unavailable
    }

    pub async fn execute(&mut self, call: &NativeToolCall) -> NativeResult<String> {
        self.cancellation.check()?;
        if utf16_len(&call.function.arguments) > MAX_ARGUMENT_UNITS {
            return Ok(rejection("Tool arguments exceed the 4096-character limit."));
        }
        let arguments = match parse_arguments(&call.function.arguments) {
            Ok(arguments) => arguments,
            Err(message) => return Ok(rejection(&message)),
        };
        let result = match call.function.name.as_str() {
            "read_diff" => self.read_diff(&arguments),
            "read_file_range" => self.read_file_range(&arguments).await,
            "search_code" => self.search_code(&arguments).await,
            "list_dir" => self.list_dir(&arguments).await,
            "run_verification" => self.run_verification(&arguments).await,
            _ => {
                return Ok(
                    "Tool denied: only read_diff, read_file_range, search_code, list_dir and run_verification are allowed."
                        .to_string(),
                );
            }
        };
        self.cancellation.check()?;
        match result {
            Ok(output) => Ok(truncate_output(output)),
            Err(NativeError::Tool(message)) => Ok(rejection(&message)),
            Err(NativeError::Cancelled) => Err(NativeError::Cancelled),
            Err(_) => {
                self.snapshot_unavailable = true;
                Ok(SNAPSHOT_UNAVAILABLE.to_string())
            }
        }
    }

    pub fn has_unavailable_snapshot(&self) -> bool {
        self.snapshot_unavailable
    }

    pub fn has_read_full_diff(&self) -> bool {
        self.diff
            .as_ref()
            .is_some_and(|diff| self.diff_read_through >= utf16_len(diff))
    }

    pub fn diff_progress(&self) -> Option<(usize, usize)> {
        self.diff
            .as_ref()
            .map(|diff| (self.diff_read_through, utf16_len(diff)))
    }

    pub fn dispose(&mut self) {
        self.entries = None;
        self.verification_workspace = None;
    }

    fn read_diff(&mut self, arguments: &Map<String, Value>) -> NativeResult<String> {
        ensure_allowed(arguments, &["offset"])?;
        let offset = optional_integer(arguments, "offset", 0)?;
        let Some(diff) = self.diff.as_deref() else {
            return Err(NativeError::Io(
                "No captured diff is available.".to_string(),
            ));
        };
        let total = utf16_len(diff);
        if offset > total {
            return Err(NativeError::Tool(
                "Diff offset is outside the captured evidence. Restart at offset=0.".to_string(),
            ));
        }
        let (output, end) = diff_page(offset, diff, total)?;
        if offset <= self.diff_read_through {
            self.diff_read_through = self.diff_read_through.max(end);
        }
        Ok(output)
    }

    async fn read_file_range(&mut self, arguments: &Map<String, Value>) -> NativeResult<String> {
        ensure_allowed(arguments, &["path", "start_line", "end_line"])?;
        let path = required_string(arguments, "path", 512)?;
        validate_path(&path)?;
        let start_line = required_integer(arguments, "start_line", 1)? as usize;
        let end_line = required_integer(arguments, "end_line", 1)? as usize;
        if end_line < start_line {
            return Err(NativeError::Tool(
                "end_line must be greater than or equal to start_line.".to_string(),
            ));
        }
        if !permitted(&path) {
            return Err(NativeError::Tool(
                "Path is excluded by inspection policy; secret and generated files cannot be read."
                    .to_string(),
            ));
        }
        let normalized = path.strip_prefix("./").unwrap_or(&path);
        let file = self
            .files()
            .await?
            .into_iter()
            .find(|entry| entry.file == normalized)
            .ok_or_else(|| {
                NativeError::Tool(
                    "File not found among permitted regular snapshot files. Check the path with list_dir; symlinks and submodules cannot be read."
                        .to_string(),
                )
            })?;
        if file.size > MAX_FILE_BYTES {
            return Err(NativeError::Tool(
                "File exceeds the 1 MiB inspection limit. Return INCOMPLETE if this evidence is required."
                    .to_string(),
            ));
        }
        let content = self
            .git(
                &["cat-file".to_string(), "blob".to_string(), file.object],
                MAX_FILE_BYTES,
            )
            .await?;
        if content.contains('\0') {
            return Err(NativeError::Tool(
                "Binary files cannot be inspected.".to_string(),
            ));
        }
        let mut lines = content.split('\n').collect::<Vec<_>>();
        if lines.last() == Some(&"") {
            lines.pop();
        }
        if start_line > lines.len() {
            return Err(NativeError::Tool(format!(
                "start_line is past EOF; the file has {} lines.",
                lines.len()
            )));
        }
        let end = end_line.min(lines.len());
        if end - start_line + 1 > MAX_FILE_LINES {
            return Err(NativeError::Tool(format!(
                "Read at most {MAX_FILE_LINES} lines per call. Reduce end_line or advance start_line."
            )));
        }
        Ok(lines[start_line - 1..end]
            .iter()
            .enumerate()
            .map(|(index, line)| format!("{}: {line}", start_line + index))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    async fn search_code(&mut self, arguments: &Map<String, Value>) -> NativeResult<String> {
        ensure_allowed(arguments, &["query", "path_pattern", "offset"])?;
        let query = required_string(arguments, "query", 256)?;
        if query.is_empty() {
            return Err(NativeError::Tool(
                "String must contain at least 1 character(s)".to_string(),
            ));
        }
        if query.contains('\0') {
            return Err(NativeError::Tool(
                "Search query must not contain NUL characters.".to_string(),
            ));
        }
        let path_pattern = arguments
            .get("path_pattern")
            .map(|_| required_string(arguments, "path_pattern", 256))
            .transpose()?
            .unwrap_or_else(|| "**/*".to_string());
        validate_path(&path_pattern)?;
        let offset = optional_integer(arguments, "offset", 0)?;
        let pattern = Glob::new(&path_pattern).map_err(|_| {
            NativeError::Tool("path_pattern is not a valid workspace glob.".to_string())
        })?;
        let matcher = pattern.compile_matcher();
        let files = self
            .files()
            .await?
            .into_iter()
            .filter(|entry| entry.size <= MAX_FILE_BYTES && matcher.is_match(&entry.file))
            .collect::<Vec<_>>();
        self.search_page(&files, &query, offset).await
    }

    async fn list_dir(&mut self, arguments: &Map<String, Value>) -> NativeResult<String> {
        ensure_allowed(arguments, &["path"])?;
        let path = required_string(arguments, "path", 512)?;
        validate_path(&path)?;
        let directory = path
            .strip_prefix("./")
            .unwrap_or(&path)
            .trim_end_matches('/');
        let prefix = if directory == "." {
            String::new()
        } else {
            format!("{directory}/")
        };
        let mut names = BTreeSet::new();
        for entry in self.files().await? {
            let Some(relative) = entry.file.strip_prefix(&prefix) else {
                continue;
            };
            let name = match relative.find('/') {
                Some(index) => &relative[..=index],
                None => relative,
            };
            names.insert(name.to_string());
        }
        let total = names.len();
        let entries = names.into_iter().take(100).collect::<Vec<_>>();
        Ok(serde_json::to_string(&json!({
            "entries": entries,
            "truncated": total > 100,
        }))
        .unwrap_or_else(|_| "{\"entries\":[],\"truncated\":false}".to_string()))
    }

    async fn run_verification(&mut self, arguments: &Map<String, Value>) -> NativeResult<String> {
        ensure_allowed(arguments, &["executable", "args", "working_directory"])?;
        let executable = required_string(arguments, "executable", 256)?;
        if executable.contains('/') || executable.contains('\\') || executable.starts_with('-') {
            return Err(NativeError::Tool(
                "executable must be a command name without a path.".to_string(),
            ));
        }
        let args = arguments
            .get("args")
            .and_then(Value::as_array)
            .ok_or_else(|| NativeError::Tool("args must be an array of strings.".to_string()))?;
        if args.len() > 128 {
            return Err(NativeError::Tool(
                "args must contain at most 128 strings.".to_string(),
            ));
        }
        let args = args
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|value| !value.contains('\0') && utf16_len(value) <= 1024)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        NativeError::Tool(
                            "args must contain strings of at most 1024 characters.".to_string(),
                        )
                    })
            })
            .collect::<NativeResult<Vec<_>>>()?;
        let working_directory = arguments
            .get("working_directory")
            .map(|_| required_string(arguments, "working_directory", 512))
            .transpose()?
            .unwrap_or_else(|| ".".to_string());
        if working_directory != "." {
            validate_path(&working_directory)?;
        }
        let display = serde_json::to_string(&json!({
            "executable": executable,
            "args": args,
            "workingDirectory": working_directory,
        }))
        .unwrap_or_else(|_| "<invalid command>".to_string());
        if utf16_len(&display) > MAX_VERIFICATION_COMMAND_UNITS {
            return Err(NativeError::Tool(format!(
                "Verification command must not exceed {MAX_VERIFICATION_COMMAND_UNITS} characters."
            )));
        }
        {
            let mut report = self
                .verification_report
                .lock()
                .expect("verification report lock");
            if report.commands.len() >= MAX_VERIFICATION_COMMANDS {
                return Err(NativeError::Tool(format!(
                    "At most {MAX_VERIFICATION_COMMANDS} verification commands may run per review."
                )));
            }
            report.commands.push(ReviewTestReport {
                command: display.clone(),
                exit_code: 125,
                summary: "Command has not completed.".to_string(),
                output: None,
                started: false,
            });
        }
        let report_index = self
            .verification_report
            .lock()
            .expect("verification report lock")
            .commands
            .len()
            - 1;

        let result = self
            .execute_verification_command(&executable, &args, &working_directory)
            .await;
        self.verification_workspace = None;
        let (exit_code, summary, output, started) = match result {
            Ok(report) => report,
            Err(NativeError::Cancelled) => return Err(NativeError::Cancelled),
            Err(error) => {
                self.verification_unavailable = true;
                (
                    125,
                    "The verification process could not be started.".to_string(),
                    Some(error.to_string()),
                    false,
                )
            }
        };
        {
            let mut report = self
                .verification_report
                .lock()
                .expect("verification report lock");
            if let Some(command) = report.commands.get_mut(report_index) {
                command.exit_code = exit_code;
                command.summary = summary.clone();
                command.output = output.clone();
                command.started = started;
            }
        }
        Ok(serde_json::to_string(&json!({
            "command": display,
            "exitCode": exit_code,
            "summary": summary,
            "started": started,
            "output": output
                .as_deref()
                .map(|value| truncate_utf16(value, MAX_VERIFICATION_TOOL_OUTPUT)),
        }))
        .unwrap_or_else(|_| "{\"started\":false}".to_string()))
    }

    async fn execute_verification_command(
        &mut self,
        executable: &str,
        args: &[String],
        working_directory: &str,
    ) -> NativeResult<(i64, String, Option<String>, bool)> {
        let workspace = self.ensure_verification_workspace().await?;
        let snapshot_root = workspace.root.clone();
        let home_directory = workspace.home.clone();
        let temp_directory = workspace.tmp.clone();
        let linked_dependency_dirs = workspace.linked_dependency_dirs.clone();
        let cwd = if working_directory == "." {
            snapshot_root.clone()
        } else {
            snapshot_root.join(working_directory)
        };
        let cwd = cwd.canonicalize().map_err(|error| {
            NativeError::Configuration(format!("Verification directory is unavailable: {error}"))
        })?;
        if !cwd.starts_with(&snapshot_root) {
            return Err(NativeError::Configuration(
                "Verification directory escaped its snapshot.".to_string(),
            ));
        }
        if linked_dependency_dirs
            .iter()
            .any(|dir| cwd == *dir || cwd.starts_with(dir))
        {
            return Err(NativeError::Configuration(
                "Verification directory cannot target a linked dependency directory.".to_string(),
            ));
        }

        let mut command = verification_command(
            &snapshot_root,
            &cwd,
            &home_directory,
            &temp_directory,
            executable,
            args,
            &self.verification_programs,
        )?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                NativeError::Io(format!("Verification process unavailable: {error}"))
            })?;
        #[cfg(unix)]
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(read_output_tail(pipe, MAX_VERIFICATION_OUTPUT, true)));
        let stderr = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(read_output_tail(pipe, MAX_VERIFICATION_OUTPUT, false)));
        let status = tokio::select! {
            _ = self.cancellation.cancelled() => {
                terminate_verification(&mut child).await;
                return Err(NativeError::Cancelled);
            }
            result = tokio::time::timeout(VERIFICATION_TIMEOUT, child.wait()) => match result {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => return Err(NativeError::Io(error.to_string())),
                Err(_) => {
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        terminate_process_group(pid, &mut child).await;
                    } else {
                        terminate_verification(&mut child).await;
                    }
                    #[cfg(not(unix))]
                    terminate_verification(&mut child).await;
                    let (stdout, started) = await_output(stdout).await;
                    let (stderr, _) = await_output(stderr).await;
                    let stdout = strip_verification_marker(&stdout);
                    let output = join_output(stdout, &stderr);
                    if !started {
                        self.verification_unavailable = true;
                    }
                    return Ok((
                        124,
                        if started {
                            "Verification command timed out after 30 minutes.".to_string()
                        } else {
                            "Verification executable was unavailable.".to_string()
                        },
                        (!output.is_empty()).then_some(truncate_utf16(&output, MAX_VERIFICATION_OUTPUT).to_string()),
                        started,
                    ));
                }
            }
        };
        let (stdout, started) = await_output(stdout).await;
        let (stderr, _) = await_output(stderr).await;
        let stdout = strip_verification_marker(&stdout);
        let output = join_output(stdout, &stderr);
        if !started {
            self.verification_unavailable = true;
            return Ok((
                status.code().map(i64::from).unwrap_or(127),
                "Verification executable was unavailable.".to_string(),
                Some(truncate_utf16(&output, MAX_VERIFICATION_OUTPUT).to_string()),
                false,
            ));
        }
        let exit_code = status.code().map(i64::from).unwrap_or(1);
        let summary = if !started {
            "Verification executable was unavailable.".to_string()
        } else if exit_code == 0 {
            "Verification command completed successfully.".to_string()
        } else {
            output
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(|line| truncate_utf16(line, 256).to_string())
                .unwrap_or_else(|| format!("Verification command exited with code {exit_code}."))
        };
        Ok((
            exit_code,
            summary,
            (!output.is_empty())
                .then_some(truncate_utf16(&output, MAX_VERIFICATION_OUTPUT).to_string()),
            started,
        ))
    }

    async fn ensure_verification_workspace(&mut self) -> NativeResult<&VerificationWorkspace> {
        if self.verification_workspace.is_none() {
            let temporary = tempfile::Builder::new()
                .prefix("ads-review-snapshot-")
                .tempdir()
                .map_err(|error| NativeError::Io(error.to_string()))?;
            let root = temporary.path().join("workspace");
            let home = temporary.path().join("home");
            let tmp = temporary.path().join("tmp");
            fs::create_dir(&root).map_err(|error| NativeError::Io(error.to_string()))?;
            fs::create_dir_all(home.join(".cache"))
                .map_err(|error| NativeError::Io(error.to_string()))?;
            fs::create_dir(&tmp).map_err(|error| NativeError::Io(error.to_string()))?;
            let files = self.verification_files().await?;
            self.materialize_verification_files(&root, &files).await?;
            let snapshot_root = root.canonicalize().map_err(|error| {
                NativeError::Configuration(format!("Verification snapshot is unavailable: {error}"))
            })?;
            let linked_dependency_dirs =
                self.link_workspace_dependency_dirs(&snapshot_root, &files)?;
            self.verification_workspace = Some(VerificationWorkspace {
                _temporary: temporary,
                root: snapshot_root,
                home,
                tmp,
                linked_dependency_dirs,
            });
        }
        Ok(self
            .verification_workspace
            .as_ref()
            .expect("verification workspace initialized"))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn materialize_verification_snapshot(&mut self) -> NativeResult<PathBuf> {
        Ok(self.ensure_verification_workspace().await?.root.clone())
    }

    fn link_workspace_dependency_dirs(
        &self,
        snapshot_root: &Path,
        files: &[VerificationFile],
    ) -> NativeResult<Vec<PathBuf>> {
        let Ok(canonical_workspace) = self.workspace.canonicalize() else {
            return Ok(Vec::new());
        };
        let mut tracked_dirs = BTreeSet::new();
        tracked_dirs.insert(PathBuf::new());
        for file in files {
            if let Some(parent) = file.path.parent() {
                insert_ancestor_dirs(&mut tracked_dirs, parent);
            }
        }

        let mut candidates = Vec::new();
        for dir in tracked_dirs {
            if path_contains_dependency_dir(&dir) {
                continue;
            }
            let snapshot_parent = if dir.as_os_str().is_empty() {
                snapshot_root.to_path_buf()
            } else {
                snapshot_root.join(&dir)
            };
            if !fs::symlink_metadata(&snapshot_parent)
                .is_ok_and(|metadata| metadata.file_type().is_dir())
            {
                continue;
            }
            for dep_name in LINKABLE_DEPENDENCY_DIRS {
                let rel = if dir.as_os_str().is_empty() {
                    PathBuf::from(dep_name)
                } else {
                    dir.join(dep_name)
                };
                let snapshot_target = snapshot_root.join(&rel);
                // Never shadow or merge with paths that are tracked in the reviewed commit.
                if fs::symlink_metadata(&snapshot_target).is_ok() {
                    continue;
                }
                let Some(canonical_dep_dir) =
                    resolve_safe_workspace_dir(&canonical_workspace, &rel)
                else {
                    continue;
                };
                candidates.push((*dep_name, canonical_dep_dir, snapshot_target));
            }
        }

        let safe_node_modules_dirs: Vec<PathBuf> = candidates
            .iter()
            .filter(|(dep_name, _, _)| *dep_name == "node_modules")
            .map(|(_, canonical_dep_dir, _)| canonical_dep_dir.clone())
            .collect();
        let candidate_snapshot_targets: Vec<PathBuf> = candidates
            .iter()
            .map(|(_, _, snapshot_target)| snapshot_target.clone())
            .collect();

        let mut linked = Vec::new();
        for (dep_name, canonical_dep_dir, snapshot_target) in candidates {
            let materialized = if dep_name == "node_modules" {
                link_node_modules_dir(
                    &canonical_workspace,
                    &canonical_dep_dir,
                    &safe_node_modules_dirs,
                    &candidate_snapshot_targets,
                    snapshot_root,
                    &snapshot_target,
                )?
            } else {
                link_venv_dir(
                    &canonical_workspace,
                    &canonical_dep_dir,
                    &candidate_snapshot_targets,
                    snapshot_root,
                    &snapshot_target,
                )?
            };
            if materialized {
                linked.push(snapshot_target);
            }
        }
        Ok(linked)
    }

    async fn verification_files(&self) -> NativeResult<Vec<VerificationFile>> {
        self.cancellation.check()?;
        let mut command = git_command(&self.workspace);
        command
            .args(["ls-tree", "-r", "-l", "-z", "--full-tree", &self.commit])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| NativeError::Io(error.to_string()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| NativeError::Io("Git tree output is unavailable.".to_string()))?;
        let tree = tokio::select! {
            _ = self.cancellation.cancelled() => return Err(NativeError::Cancelled),
            result = tokio::time::timeout(
                SNAPSHOT_TIMEOUT,
                read_limited(&mut stdout, MAX_VERIFICATION_TREE_BYTES),
            ) => match result {
                Ok(Ok(tree)) => tree,
                Ok(Err(error)) => return Err(NativeError::Io(error.to_string())),
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(NativeError::Io("Snapshot tree listing timed out.".to_string()));
                }
            }
        };
        let status = tokio::select! {
            _ = self.cancellation.cancelled() => {
                let _ = child.kill().await;
                return Err(NativeError::Cancelled);
            }
            result = tokio::time::timeout(SNAPSHOT_TIMEOUT, child.wait()) => match result {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => return Err(NativeError::Io(error.to_string())),
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(NativeError::Io("Snapshot tree listing timed out.".to_string()));
                }
            }
        };
        if !status.success() {
            return Err(NativeError::Io(
                "The exact reviewed commit tree is unavailable or exceeds its metadata limit."
                    .to_string(),
            ));
        }
        let mut total_size = 0u64;
        let mut files = Vec::new();
        for record in tree
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let separator = record
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or_else(|| {
                    NativeError::Io(
                        "The reviewed commit tree contains an invalid entry.".to_string(),
                    )
                })?;
            let metadata = &record[..separator];
            let raw_path = &record[separator + 1..];
            let metadata = std::str::from_utf8(metadata).map_err(|_| {
                NativeError::Io("The reviewed commit tree metadata is invalid.".to_string())
            })?;
            let fields = metadata.split_ascii_whitespace().collect::<Vec<_>>();
            if fields.len() != 4 || fields[1] != "blob" {
                return Err(NativeError::Io(
                    "Verification snapshots containing submodules or unsupported Git entries are unavailable."
                        .to_string(),
                ));
            }
            if !matches!(fields[0], "100644" | "100755" | "120000")
                || !commit_hash_regex().is_match(fields[2])
            {
                return Err(NativeError::Io(
                    "The reviewed commit contains an unsupported file entry.".to_string(),
                ));
            }
            let path = std::str::from_utf8(raw_path).map_err(|_| {
                NativeError::Io("Verification requires UTF-8 repository paths.".to_string())
            })?;
            if !safe_snapshot_path(path) {
                return Err(NativeError::Io(
                    "The reviewed commit contains an unsafe repository path.".to_string(),
                ));
            }
            let size = fields[3].parse::<u64>().map_err(|_| {
                NativeError::Io("The reviewed commit contains an invalid blob size.".to_string())
            })?;
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| NativeError::Io("Reviewed source size overflowed.".to_string()))?;
            if total_size > MAX_VERIFICATION_SOURCE_BYTES {
                return Err(NativeError::Io(format!(
                    "Reviewed source exceeds the {} MiB verification limit.",
                    MAX_VERIFICATION_SOURCE_BYTES / (1024 * 1024)
                )));
            }
            files.push(VerificationFile {
                path: PathBuf::from(path),
                object: fields[2].to_string(),
                size,
                mode: fields[0].to_string(),
            });
        }
        Ok(files)
    }

    async fn materialize_verification_files(
        &self,
        root: &Path,
        files: &[VerificationFile],
    ) -> NativeResult<()> {
        if files.is_empty() {
            return Ok(());
        }
        let mut command = git_command(&self.workspace);
        command
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| NativeError::Io(error.to_string()))?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| NativeError::Io("Git object input is unavailable.".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| NativeError::Io("Git object output is unavailable.".to_string()))?;
        let mut output = BufReader::new(stdout);
        let materialize = async {
            for file in files {
                self.cancellation.check()?;
                input
                    .write_all(format!("{}\n", file.object).as_bytes())
                    .await
                    .map_err(|error| NativeError::Io(error.to_string()))?;
                input
                    .flush()
                    .await
                    .map_err(|error| NativeError::Io(error.to_string()))?;
                let mut header = String::new();
                output
                    .read_line(&mut header)
                    .await
                    .map_err(|error| NativeError::Io(error.to_string()))?;
                let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
                if fields.len() != 3
                    || fields[0] != file.object
                    || fields[1] != "blob"
                    || fields[2].parse::<u64>().ok() != Some(file.size)
                {
                    return Err(NativeError::Io(
                        "Git could not read an exact reviewed source blob.".to_string(),
                    ));
                }
                let target = root.join(&file.path);
                let parent = target.parent().ok_or_else(|| {
                    NativeError::Io("Reviewed source path has no parent.".to_string())
                })?;
                fs::create_dir_all(parent).map_err(|error| NativeError::Io(error.to_string()))?;
                if file.mode == "120000" {
                    if file.size > 4096 {
                        return Err(NativeError::Io(
                            "Reviewed source contains an oversized symbolic link.".to_string(),
                        ));
                    }
                    let mut link_target = vec![0; file.size as usize];
                    output
                        .read_exact(&mut link_target)
                        .await
                        .map_err(|error| NativeError::Io(error.to_string()))?;
                    create_snapshot_symlink(&link_target, &target)?;
                } else {
                    let mut destination = tokio::fs::File::create(&target)
                        .await
                        .map_err(|error| NativeError::Io(error.to_string()))?;
                    let copied =
                        tokio::io::copy(&mut (&mut output).take(file.size), &mut destination)
                            .await
                            .map_err(|error| NativeError::Io(error.to_string()))?;
                    if copied != file.size {
                        return Err(NativeError::Io(
                            "Git returned a truncated reviewed source blob.".to_string(),
                        ));
                    }
                    destination
                        .flush()
                        .await
                        .map_err(|error| NativeError::Io(error.to_string()))?;
                    #[cfg(unix)]
                    if file.mode == "100755" {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
                            .map_err(|error| NativeError::Io(error.to_string()))?;
                    }
                }
                let mut separator = [0u8; 1];
                output
                    .read_exact(&mut separator)
                    .await
                    .map_err(|error| NativeError::Io(error.to_string()))?;
                if separator[0] != b'\n' {
                    return Err(NativeError::Io(
                        "Git returned a malformed reviewed source blob.".to_string(),
                    ));
                }
            }
            Ok(())
        };
        let result = tokio::select! {
            _ = self.cancellation.cancelled() => Err(NativeError::Cancelled),
            result = tokio::time::timeout(SNAPSHOT_TIMEOUT, materialize) => match result {
                Ok(result) => result,
                Err(_) => Err(NativeError::Io("Snapshot materialization timed out.".to_string())),
            }
        };
        drop(input);
        if let Err(error) = result {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error);
        }
        let status = tokio::select! {
            _ = self.cancellation.cancelled() => {
                let _ = child.kill().await;
                return Err(NativeError::Cancelled);
            }
            result = tokio::time::timeout(SNAPSHOT_TIMEOUT, child.wait()) => match result {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => return Err(NativeError::Io(error.to_string())),
                Err(_) => {
                    let _ = child.kill().await;
                    return Err(NativeError::Io("Snapshot materialization timed out.".to_string()));
                }
            }
        };
        if !status.success() {
            return Err(NativeError::Io(
                "Git could not read the reviewed commit objects.".to_string(),
            ));
        }
        Ok(())
    }

    async fn files(&mut self) -> NativeResult<Vec<SnapshotEntry>> {
        if self.entries.is_none() {
            let output = self
                .git(
                    &[
                        "ls-tree".to_string(),
                        "-r".to_string(),
                        "-l".to_string(),
                        "-z".to_string(),
                        self.commit.clone(),
                    ],
                    2 * 1024 * 1024,
                )
                .await?;
            let entries = output
                .split('\0')
                .filter_map(|entry| {
                    let captures = snapshot_entry_regex().captures(entry)?;
                    let file = captures.get(4)?.as_str().to_string();
                    if !permitted(&file) {
                        return None;
                    }
                    Some(SnapshotEntry {
                        object: captures.get(2)?.as_str().to_string(),
                        size: captures.get(3)?.as_str().parse().ok()?,
                        file,
                    })
                })
                .collect::<Vec<_>>();
            self.entries = Some(entries);
        }
        Ok(self.entries.clone().unwrap_or_default())
    }

    async fn search_page(
        &self,
        files: &[SnapshotEntry],
        query: &str,
        offset: usize,
    ) -> NativeResult<String> {
        if files.is_empty() {
            return encode_page(offset, "", 0);
        }
        self.cancellation.check()?;
        let mut command = git_command(&self.workspace);
        command.args([
            "grep",
            "-I",
            "-n",
            "-F",
            "--no-textconv",
            "--no-recurse-submodules",
            "-e",
            query,
            &self.commit,
            "--",
        ]);
        for file in files {
            command.arg(format!(":(literal){}", file.file));
        }
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(|error| {
            if error.raw_os_error() == Some(libc::E2BIG) {
                NativeError::Tool(
                    "Search exceeds the process argument limit. Narrow path_pattern.".to_string(),
                )
            } else {
                NativeError::Io("Snapshot search failed or exceeded its time limit.".to_string())
            }
        })?;
        let Some(mut stdout) = child.stdout.take() else {
            return Err(NativeError::Io(
                "Snapshot search failed or exceeded its time limit.".to_string(),
            ));
        };
        let search = async {
            let end_offset = offset.saturating_add(SEARCH_PAGE_CHARS);
            let mut pending = Vec::new();
            let mut content = String::new();
            let mut total = 0usize;
            let mut buffer = [0u8; 8_192];
            loop {
                let read = stdout
                    .read(&mut buffer)
                    .await
                    .map_err(|error| NativeError::Io(error.to_string()))?;
                if read == 0 {
                    break;
                }
                pending.extend_from_slice(&buffer[..read]);
                let valid_len = match std::str::from_utf8(&pending) {
                    Ok(_) => pending.len(),
                    Err(error) => error.valid_up_to(),
                };
                if valid_len == 0 {
                    continue;
                }
                let chunk = String::from_utf8_lossy(&pending[..valid_len]).into_owned();
                for character in chunk.chars() {
                    let width = character.len_utf16();
                    if total >= offset && total < end_offset {
                        content.push(character);
                    }
                    total += width;
                }
                pending.drain(..valid_len);
            }
            if !pending.is_empty() {
                for character in String::from_utf8_lossy(&pending).chars() {
                    let width = character.len_utf16();
                    if total >= offset && total < end_offset {
                        content.push(character);
                    }
                    total += width;
                }
            }
            let status = child
                .wait()
                .await
                .map_err(|error| NativeError::Io(error.to_string()))?;
            if !matches!(status.code(), Some(0 | 1)) {
                return Err(NativeError::Io(
                    "Snapshot search failed or exceeded its time limit.".to_string(),
                ));
            }
            Ok((content, total))
        };
        let (content, total) = tokio::select! {
            _ = self.cancellation.cancelled() => return Err(NativeError::Cancelled),
            result = tokio::time::timeout(GIT_TIMEOUT, search) => match result {
                Ok(result) => result?,
                Err(_) => return Err(NativeError::Io("Snapshot search failed or exceeded its time limit.".to_string())),
            },
        };
        encode_page(offset, &content, total)
    }

    async fn git(&self, args: &[String], max_buffer: usize) -> NativeResult<String> {
        self.cancellation.check()?;
        let mut command = git_command(&self.workspace);
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        let output = tokio::select! {
            _ = self.cancellation.cancelled() => return Err(NativeError::Cancelled),
            result = tokio::time::timeout(GIT_TIMEOUT, command.output()) => match result {
                Ok(Ok(output)) => output,
                _ => return Err(NativeError::Io("Snapshot inspection failed or exceeded its output/time limit.".to_string())),
            },
        };
        if output.stdout.len() > max_buffer || !output.status.success() {
            return Err(NativeError::Io(
                "Snapshot inspection failed or exceeded its output/time limit.".to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

pub fn reviewer_tools() -> Vec<NativeToolDefinition> {
    vec![
        tool(
            "read_diff",
            "Read the captured exact review diff in pages of up to 7000 characters. Start offset=0 and follow next_offset until done. Required for a diff too large for the initial prompt.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"offset": {"type": "integer", "minimum": 0}}
            }),
        ),
        tool(
            "read_file_range",
            "Read up to 200 numbered lines from a regular file of at most 1 MiB in the reviewed Git commit, not the mutable working tree. end_line is clamped to EOF before the line budget is checked. Output is capped at 8000 characters; request a smaller range if truncated. Correct rejected paths/ranges and retry.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {"type": "string"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1}
                },
                "required": ["path", "start_line", "end_line"]
            }),
        ),
        tool(
            "search_code",
            "Search literal text (1-256 characters) in permitted regular files of at most 1 MiB in the reviewed commit. path_pattern is a workspace-relative glob. Returns 1000-character pages with offset, content, next_offset, done and total_chars. Start offset=0 and follow next_offset with the same query/glob until done. Narrow path_pattern for large result sets.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 256},
                    "path_pattern": {"type": "string", "maxLength": 256},
                    "offset": {"type": "integer", "minimum": 0}
                },
                "required": ["query"]
            }),
        ),
        tool(
            "list_dir",
            "List direct children in the reviewed commit. Use path '.' for the root. Symlinks, submodules, secrets and generated directories are excluded.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        ),
        tool(
            "run_verification",
            "Run one bounded verification command against the exact reviewed commit in a disposable snapshot copy. The selected executable and arguments are passed literally; the runner applies process limits and a cleared environment but is not an OS sandbox. Inspect the diff/manifests first and choose relevant, non-destructive checks. Results record whether the executable started and its exit status.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "executable": {"type": "string", "minLength": 1, "maxLength": 256},
                    "args": {"type": "array", "maxItems": 128, "items": {"type": "string", "maxLength": 1024}},
                    "working_directory": {"type": "string", "maxLength": 512}
                },
                "required": ["executable", "args"]
            }),
        ),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerificationResourceLimits {
    cpu_seconds: u64,
    address_space_bytes: u64,
    process_count: u64,
    file_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct InheritedHardLimits {
    cpu_seconds: Option<u64>,
    address_space_bytes: Option<u64>,
    process_count: Option<u64>,
    file_bytes: Option<u64>,
}

#[cfg(unix)]
macro_rules! read_hard_rlimit {
    ($resource:expr) => {{
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let rc = unsafe { libc::getrlimit($resource, &mut rlim) };
        if rc != 0 || rlim.rlim_max == libc::RLIM_INFINITY {
            None
        } else {
            Some(rlim.rlim_max as u64)
        }
    }};
}

impl InheritedHardLimits {
    fn current() -> Self {
        #[cfg(unix)]
        {
            Self {
                cpu_seconds: read_hard_rlimit!(libc::RLIMIT_CPU),
                address_space_bytes: read_hard_rlimit!(libc::RLIMIT_AS),
                process_count: read_hard_rlimit!(libc::RLIMIT_NPROC),
                file_bytes: read_hard_rlimit!(libc::RLIMIT_FSIZE),
            }
        }
        #[cfg(not(unix))]
        {
            Self::default()
        }
    }
}

impl VerificationResourceLimits {
    const fn desired() -> Self {
        Self {
            cpu_seconds: MAX_VERIFICATION_CPU_SECONDS,
            address_space_bytes: MAX_VERIFICATION_ADDRESS_SPACE_BYTES,
            process_count: MAX_VERIFICATION_PROCESS_COUNT,
            file_bytes: MAX_VERIFICATION_FILE_BYTES,
        }
    }

    fn resolve() -> Self {
        Self::desired().clamp_to(InheritedHardLimits::current())
    }

    fn clamp_to(self, hard: InheritedHardLimits) -> Self {
        let clamp = |desired: u64, hard: Option<u64>| match hard {
            Some(limit) => desired.min(limit),
            None => desired,
        };
        Self {
            cpu_seconds: clamp(self.cpu_seconds, hard.cpu_seconds),
            address_space_bytes: clamp(self.address_space_bytes, hard.address_space_bytes),
            process_count: clamp(self.process_count, hard.process_count),
            file_bytes: clamp(self.file_bytes, hard.file_bytes),
        }
    }
}

fn verification_command(
    snapshot_root: &Path,
    working_directory: &Path,
    home_directory: &Path,
    temp_directory: &Path,
    executable: &str,
    args: &[String],
    programs: &VerificationPrograms,
) -> NativeResult<Command> {
    verification_command_with_limits(
        snapshot_root,
        working_directory,
        home_directory,
        temp_directory,
        executable,
        args,
        programs,
        VerificationResourceLimits::resolve(),
    )
}

#[allow(clippy::too_many_arguments)]
fn verification_command_with_limits(
    snapshot_root: &Path,
    working_directory: &Path,
    home_directory: &Path,
    temp_directory: &Path,
    executable: &str,
    args: &[String],
    programs: &VerificationPrograms,
    limits: VerificationResourceLimits,
) -> NativeResult<Command> {
    let mut command = Command::new(&programs.resource_limiter);
    command.env_clear();
    command.env("HOME", home_directory);
    command.env("TMPDIR", temp_directory);
    command.env("XDG_CACHE_HOME", home_directory.join(".cache"));
    command.env("CARGO_NET_OFFLINE", "true");
    command.env("NPM_CONFIG_OFFLINE", "true");
    command.env("NPM_CONFIG_UPDATE_NOTIFIER", "false");
    command.env("NPM_CONFIG_CACHE", home_directory.join(".npm"));
    command.env("GOPROXY", "off");
    command.env("GOSUMDB", "off");
    command.env("GOCACHE", home_directory.join(".cache").join("go-build"));
    command.env("PIP_NO_INDEX", "1");
    command.env("PYTHONDONTWRITEBYTECODE", "1");

    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    let mut cargo_bin = None;
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| host_home.as_ref().map(|home| home.join(".cargo")));
    if let Some(cargo_home) = cargo_home.filter(|path| path.is_dir()) {
        let bin = cargo_home.join("bin");
        if bin.is_dir() {
            cargo_bin = Some(bin);
        }
        command.env("CARGO_HOME", cargo_home);
    }
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| host_home.as_ref().map(|home| home.join(".rustup")));
    if let Some(rustup_home) = rustup_home.filter(|path| path.is_dir()) {
        command.env("RUSTUP_HOME", rustup_home);
    }
    let go_mod_cache = std::env::var_os("GOMODCACHE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("GOPATH")
                .map(PathBuf::from)
                .map(|gopath| gopath.join("pkg").join("mod"))
        })
        .or_else(|| {
            host_home
                .as_ref()
                .map(|home| home.join("go").join("pkg").join("mod"))
        });
    if let Some(go_mod_cache) = go_mod_cache.filter(|path| path.is_dir()) {
        command.env("GOMODCACHE", go_mod_cache);
    }

    let existing_path = std::env::var_os("PATH");
    let (path_value, virtual_env) = build_verification_path(
        snapshot_root,
        working_directory,
        existing_path.as_deref(),
        cargo_bin.as_deref(),
    );
    if let Some(virtual_env) = virtual_env {
        command.env("VIRTUAL_ENV", virtual_env);
    }
    command.env("PATH", path_value);
    command.args([
        format!("--cpu={}:{}", limits.cpu_seconds, limits.cpu_seconds),
        format!(
            "--as={}:{}",
            limits.address_space_bytes, limits.address_space_bytes
        ),
        format!("--nproc={}:{}", limits.process_count, limits.process_count),
        format!("--fsize={}:{}", limits.file_bytes, limits.file_bytes),
        "--".to_string(),
        "/bin/sh".to_string(),
        "-c".to_string(),
        VERIFICATION_BOOTSTRAP.to_string(),
        "ads-verification".to_string(),
        executable.to_string(),
    ]);
    command.args(args).current_dir(working_directory);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

fn build_verification_path(
    snapshot_root: &Path,
    working_directory: &Path,
    existing_path: Option<&OsStr>,
    cargo_bin: Option<&Path>,
) -> (OsString, Option<PathBuf>) {
    let mut paths = Vec::new();
    let mut virtual_env = None;

    let mut cursor = Some(working_directory);
    while let Some(dir) = cursor {
        if !dir.starts_with(snapshot_root) {
            break;
        }
        let node_bin = dir.join("node_modules").join(".bin");
        if node_bin.is_dir() && !paths.iter().any(|entry| entry == &node_bin) {
            paths.push(node_bin);
        }
        for venv_name in [".venv", "venv"] {
            let venv_root = dir.join(venv_name);
            let venv_bin = venv_root.join("bin");
            if venv_bin.is_dir() {
                if !paths.iter().any(|entry| entry == &venv_bin) {
                    paths.push(venv_bin);
                }
                if virtual_env.is_none() {
                    virtual_env = Some(venv_root);
                }
            }
        }
        if dir == snapshot_root {
            break;
        }
        cursor = dir.parent();
    }

    let fallback = OsStr::new("/usr/local/bin:/usr/bin:/bin");
    let host_paths: Vec<PathBuf> = std::env::split_paths(
        existing_path
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback),
    )
    .collect();

    if let Some(cargo_bin) = cargo_bin.filter(|dir| dir.is_dir())
        && !paths.iter().any(|entry| entry == cargo_bin)
        && !host_paths.iter().any(|entry| entry == cargo_bin)
    {
        paths.push(cargo_bin.to_path_buf());
    }
    for entry in host_paths {
        if !paths.iter().any(|existing| existing == &entry) {
            paths.push(entry);
        }
    }

    let joined = std::env::join_paths(&paths).unwrap_or_else(|_| {
        existing_path
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback)
            .to_os_string()
    });
    (joined, virtual_env)
}

fn insert_ancestor_dirs(dirs: &mut BTreeSet<PathBuf>, dir: &Path) {
    let mut current = dir;
    while !current.as_os_str().is_empty() {
        dirs.insert(current.to_path_buf());
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
}

fn path_contains_dependency_dir(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name
            .to_str()
            .is_some_and(|segment| LINKABLE_DEPENDENCY_DIRS.contains(&segment)),
        _ => false,
    })
}

fn resolve_safe_workspace_dir(canonical_workspace: &Path, relative: &Path) -> Option<PathBuf> {
    let mut cursor = canonical_workspace.to_path_buf();
    for component in relative.components() {
        let Component::Normal(segment) = component else {
            return None;
        };
        cursor.push(segment);
        let metadata = fs::symlink_metadata(&cursor).ok()?;
        if !metadata.file_type().is_dir() {
            return None;
        }
    }
    let canonical = cursor.canonicalize().ok()?;
    canonical.starts_with(canonical_workspace).then_some(canonical)
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum DependencyTreeKind<'a> {
    NodeModules {
        safe_roots: &'a [PathBuf],
    },
    VirtualEnv {
        venv_root: &'a Path,
        bin_dir: &'a Path,
    },
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtreeScan {
    Clean,
    NeedsSanitize,
    BudgetExceeded,
}

#[cfg(unix)]
struct DependencyLinker<'a> {
    canonical_workspace: &'a Path,
    snapshot_root: &'a Path,
    candidate_snapshot_targets: &'a [PathBuf],
    kind: DependencyTreeKind<'a>,
    scan_cache: HashMap<PathBuf, SubtreeScan>,
    scan_budget: usize,
}

fn link_node_modules_dir(
    canonical_workspace: &Path,
    canonical_dep_dir: &Path,
    safe_node_modules_dirs: &[PathBuf],
    candidate_snapshot_targets: &[PathBuf],
    snapshot_root: &Path,
    snapshot_target: &Path,
) -> NativeResult<bool> {
    #[cfg(not(unix))]
    {
        let _ = (
            canonical_workspace,
            canonical_dep_dir,
            safe_node_modules_dirs,
            candidate_snapshot_targets,
            snapshot_root,
            snapshot_target,
        );
        return Ok(false);
    }

    #[cfg(unix)]
    {
        let Ok(entries) = fs::read_dir(canonical_dep_dir) else {
            return Ok(false);
        };
        let mut linker = DependencyLinker {
            canonical_workspace,
            snapshot_root,
            candidate_snapshot_targets,
            kind: DependencyTreeKind::NodeModules {
                safe_roots: safe_node_modules_dirs,
            },
            scan_cache: HashMap::new(),
            scan_budget: MAX_DEPENDENCY_SCAN_ENTRIES,
        };
        fs::create_dir(snapshot_target).map_err(|error| NativeError::Io(error.to_string()))?;
        let mut materializing = BTreeSet::new();
        materializing.insert(canonical_dep_dir.to_path_buf());
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|value| EPHEMERAL_NODE_MODULES_ENTRIES.contains(&value))
            {
                continue;
            }
            let src = entry.path();
            let dst = snapshot_target.join(&name);
            linker.link_node(&src, &dst, MAX_DEPENDENCY_DIR_DEPTH, &mut materializing)?;
        }
        Ok(true)
    }
}

fn link_venv_dir(
    canonical_workspace: &Path,
    canonical_venv_dir: &Path,
    candidate_snapshot_targets: &[PathBuf],
    snapshot_root: &Path,
    snapshot_target: &Path,
) -> NativeResult<bool> {
    #[cfg(not(unix))]
    {
        let _ = (
            canonical_workspace,
            canonical_venv_dir,
            candidate_snapshot_targets,
            snapshot_root,
            snapshot_target,
        );
        return Ok(false);
    }

    #[cfg(unix)]
    {
        let bin_dir = canonical_venv_dir.join("bin");
        let mut linker = DependencyLinker {
            canonical_workspace,
            snapshot_root,
            candidate_snapshot_targets,
            kind: DependencyTreeKind::VirtualEnv {
                venv_root: canonical_venv_dir,
                bin_dir: &bin_dir,
            },
            scan_cache: HashMap::new(),
            scan_budget: MAX_DEPENDENCY_SCAN_ENTRIES,
        };
        let mut visiting = BTreeSet::new();
        match linker.scan_subtree(canonical_venv_dir, MAX_DEPENDENCY_DIR_DEPTH, &mut visiting) {
            SubtreeScan::Clean => create_dependency_symlink(canonical_venv_dir, snapshot_target),
            SubtreeScan::NeedsSanitize => {
                let mut materializing = BTreeSet::new();
                linker.materialize_sanitized_dir(
                    canonical_venv_dir,
                    snapshot_target,
                    MAX_DEPENDENCY_DIR_DEPTH,
                    &mut materializing,
                )?;
                Ok(true)
            }
            SubtreeScan::BudgetExceeded => Ok(false),
        }
    }
}

#[cfg(unix)]
impl DependencyLinker<'_> {
    fn is_safe_internal_symlink(&self, link_path: &Path, resolved: &Path) -> bool {
        match self.kind {
            DependencyTreeKind::NodeModules { safe_roots } => safe_roots
                .iter()
                .any(|dep_dir| resolved != dep_dir && resolved.starts_with(dep_dir)),
            DependencyTreeKind::VirtualEnv { venv_root, bin_dir } => {
                if resolved != venv_root && resolved.starts_with(venv_root) {
                    return true;
                }
                // Python virtualenvs legitimately symlink `<venv>/bin/python*` to the host
                // Python interpreter executable outside the workspace.
                if !resolved.starts_with(self.canonical_workspace)
                    && link_path.parent() == Some(bin_dir)
                    && link_path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.starts_with("python"))
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = fs::metadata(resolved) {
                        return meta.file_type().is_file()
                            && (meta.permissions().mode() & 0o111) != 0;
                    }
                }
                false
            }
        }
    }

    fn scan_subtree(
        &mut self,
        dir: &Path,
        depth: usize,
        visiting: &mut BTreeSet<PathBuf>,
    ) -> SubtreeScan {
        if let Some(&cached) = self.scan_cache.get(dir) {
            return cached;
        }
        if depth == 0 || self.scan_budget == 0 {
            return SubtreeScan::BudgetExceeded;
        }
        if !visiting.insert(dir.to_path_buf()) {
            return SubtreeScan::NeedsSanitize;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            visiting.remove(dir);
            return SubtreeScan::NeedsSanitize;
        };

        let mut verdict = SubtreeScan::Clean;
        for entry in entries {
            if self.scan_budget == 0 {
                verdict = SubtreeScan::BudgetExceeded;
                break;
            }
            self.scan_budget -= 1;
            let Ok(entry) = entry else {
                verdict = SubtreeScan::NeedsSanitize;
                break;
            };
            let Ok(file_type) = entry.file_type() else {
                verdict = SubtreeScan::NeedsSanitize;
                break;
            };
            if file_type.is_file() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                match self.scan_subtree(&path, depth - 1, visiting) {
                    SubtreeScan::Clean => continue,
                    SubtreeScan::NeedsSanitize => {
                        verdict = SubtreeScan::NeedsSanitize;
                        break;
                    }
                    SubtreeScan::BudgetExceeded => {
                        verdict = SubtreeScan::BudgetExceeded;
                        break;
                    }
                }
            }
            if file_type.is_symlink() {
                let Ok(resolved) = path.canonicalize() else {
                    verdict = SubtreeScan::NeedsSanitize;
                    break;
                };
                if !self.is_safe_internal_symlink(&path, &resolved) {
                    verdict = SubtreeScan::NeedsSanitize;
                    break;
                }
                let Ok(target_meta) = fs::metadata(&resolved) else {
                    verdict = SubtreeScan::NeedsSanitize;
                    break;
                };
                if target_meta.file_type().is_dir() {
                    match self.scan_subtree(&resolved, depth - 1, visiting) {
                        SubtreeScan::Clean => continue,
                        SubtreeScan::NeedsSanitize => {
                            verdict = SubtreeScan::NeedsSanitize;
                            break;
                        }
                        SubtreeScan::BudgetExceeded => {
                            verdict = SubtreeScan::BudgetExceeded;
                            break;
                        }
                    }
                }
                if !target_meta.file_type().is_file() {
                    verdict = SubtreeScan::NeedsSanitize;
                    break;
                }
                continue;
            }
            // Reject sockets, FIFOs, device nodes, or unknown file types from wholesale linking.
            verdict = SubtreeScan::NeedsSanitize;
            break;
        }

        visiting.remove(dir);
        if verdict != SubtreeScan::BudgetExceeded {
            self.scan_cache.insert(dir.to_path_buf(), verdict);
        }
        verdict
    }

    fn materialize_sanitized_dir(
        &mut self,
        src_dir: &Path,
        dst_dir: &Path,
        depth: usize,
        materializing: &mut BTreeSet<PathBuf>,
    ) -> NativeResult<()> {
        if depth == 0 || !materializing.insert(src_dir.to_path_buf()) {
            return Ok(());
        }
        let Ok(entries) = fs::read_dir(src_dir) else {
            materializing.remove(src_dir);
            return Ok(());
        };
        fs::create_dir(dst_dir).map_err(|error| NativeError::Io(error.to_string()))?;
        for entry in entries.flatten() {
            let child_src = entry.path();
            let child_dst = dst_dir.join(entry.file_name());
            self.link_node(&child_src, &child_dst, depth - 1, materializing)?;
        }
        materializing.remove(src_dir);
        Ok(())
    }

    fn link_node(
        &mut self,
        src: &Path,
        dst: &Path,
        depth: usize,
        materializing: &mut BTreeSet<PathBuf>,
    ) -> NativeResult<()> {
        if depth == 0 {
            return Ok(());
        }
        let Ok(meta) = fs::symlink_metadata(src) else {
            return Ok(());
        };
        let file_type = meta.file_type();
        if file_type.is_file() {
            let _ = create_dependency_symlink(src, dst)?;
            return Ok(());
        }
        if file_type.is_dir() {
            let mut visiting = BTreeSet::new();
            match self.scan_subtree(src, depth, &mut visiting) {
                SubtreeScan::Clean => {
                    let _ = create_dependency_symlink(src, dst)?;
                }
                SubtreeScan::NeedsSanitize => {
                    self.materialize_sanitized_dir(src, dst, depth, materializing)?;
                }
                SubtreeScan::BudgetExceeded => {}
            }
            return Ok(());
        }
        if !file_type.is_symlink() {
            return Ok(());
        }

        let Ok(resolved) = src.canonicalize() else {
            return Ok(());
        };
        if self.is_safe_internal_symlink(src, &resolved) {
            let Ok(target_meta) = fs::metadata(&resolved) else {
                return Ok(());
            };
            if target_meta.file_type().is_file() {
                let _ = create_dependency_symlink(&resolved, dst)?;
                return Ok(());
            }
            if target_meta.file_type().is_dir() {
                let mut visiting = BTreeSet::new();
                match self.scan_subtree(&resolved, depth, &mut visiting) {
                    SubtreeScan::Clean => {
                        let _ = create_dependency_symlink(&resolved, dst)?;
                    }
                    SubtreeScan::NeedsSanitize => {
                        self.materialize_sanitized_dir(&resolved, dst, depth, materializing)?;
                    }
                    SubtreeScan::BudgetExceeded => {}
                }
            }
            return Ok(());
        }
        if let Ok(rel_in_workspace) = resolved.strip_prefix(self.canonical_workspace)
            && !rel_in_workspace.as_os_str().is_empty()
        {
            let snapshot_pkg = self.snapshot_root.join(rel_in_workspace);
            if let Ok(canonical_pkg) = snapshot_pkg.canonicalize()
                && canonical_pkg.starts_with(self.snapshot_root)
                && !self
                    .candidate_snapshot_targets
                    .iter()
                    .any(|dep| canonical_pkg == *dep || canonical_pkg.starts_with(dep))
            {
                let _ = create_dependency_symlink(&canonical_pkg, dst)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn create_dependency_symlink(target: &Path, link_path: &Path) -> NativeResult<bool> {
    std::os::unix::fs::symlink(target, link_path)
        .map_err(|error| NativeError::Io(error.to_string()))?;
    Ok(true)
}

#[cfg(not(unix))]
fn create_dependency_symlink(_target: &Path, _link_path: &Path) -> NativeResult<bool> {
    Ok(false)
}

async fn read_output_tail<R>(mut reader: R, limit: usize, capture_markers: bool) -> (String, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let verification_marker = format!("{VERIFICATION_STARTED_MARKER}\n");
    let mut prefix = Vec::new();
    let mut buffer = [0u8; 8_192];
    while let Ok(read) = reader.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        if capture_markers && prefix.len() < verification_marker.len() {
            let remaining = verification_marker.len().saturating_sub(prefix.len());
            prefix.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() > limit.saturating_mul(4) {
            let remove = bytes.len() - limit.saturating_mul(2);
            bytes.drain(..remove);
        }
    }
    let output = String::from_utf8_lossy(&bytes).into_owned();
    let started = capture_markers && prefix.starts_with(verification_marker.as_bytes());
    (truncate_utf16(&output, limit).to_string(), started)
}

async fn await_output(output: Option<tokio::task::JoinHandle<(String, bool)>>) -> (String, bool) {
    match output {
        Some(output) => output.await.unwrap_or_default(),
        None => (String::new(), false),
    }
}

fn strip_verification_marker(output: &str) -> &str {
    output
        .strip_prefix(&format!("{VERIFICATION_STARTED_MARKER}\n"))
        .unwrap_or(output)
}

async fn read_limited<R>(reader: &mut R, limit: usize) -> NativeResult<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut buffer = [0u8; 8_192];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| NativeError::Io(error.to_string()))?;
        if read == 0 {
            return Ok(output);
        }
        if output.len().saturating_add(read) > limit {
            return Err(NativeError::Io(
                "Snapshot tree metadata exceeds its size limit.".to_string(),
            ));
        }
        output.extend_from_slice(&buffer[..read]);
    }
}

fn join_output(stdout: &str, stderr: &str) -> String {
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn terminate_verification(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        terminate_process_group(pid, child).await;
        return;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(unix)]
async fn terminate_process_group(pid: u32, child: &mut tokio::process::Child) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
    let _ = child.wait().await;
}

fn tool(name: &str, description: &str, parameters: Value) -> NativeToolDefinition {
    NativeToolDefinition {
        tool_type: "function".to_string(),
        function: NativeToolFunctionDefinition {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
        },
    }
}

fn git_command(workspace: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args(["--no-pager", "-c", "core.fsmonitor=false"])
        .current_dir(workspace)
        .kill_on_drop(true);
    for (key, _) in std::env::vars() {
        if key.starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn parse_arguments(arguments: &str) -> Result<Map<String, Value>, String> {
    let value: Value = serde_json::from_str(arguments)
        .map_err(|_| "Tool arguments must be valid JSON.".to_string())?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "Tool arguments must be a JSON object.".to_string())
}

fn ensure_allowed(arguments: &Map<String, Value>, allowed: &[&str]) -> NativeResult<()> {
    if let Some(key) = arguments
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
    {
        return Err(NativeError::Tool(format!("Unrecognized key: {key}")));
    }
    Ok(())
}

fn required_string(
    arguments: &Map<String, Value>,
    key: &str,
    max_units: usize,
) -> NativeResult<String> {
    let value = arguments
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| NativeError::Tool(format!("{key}: Required string")))?;
    if value.is_empty() {
        return Err(NativeError::Tool(format!(
            "{key}: String must contain at least 1 character(s)"
        )));
    }
    if utf16_len(value) > max_units {
        return Err(NativeError::Tool(format!(
            "{key}: String must contain at most {max_units} character(s)"
        )));
    }
    Ok(value.to_string())
}

fn required_integer(arguments: &Map<String, Value>, key: &str, minimum: u64) -> NativeResult<u64> {
    arguments
        .get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value >= minimum)
        .ok_or_else(|| NativeError::Tool(format!("{key}: Expected integer >= {minimum}")))
}

fn optional_integer(
    arguments: &Map<String, Value>,
    key: &str,
    default: u64,
) -> NativeResult<usize> {
    match arguments.get(key) {
        None => Ok(default as usize),
        Some(value) => value
            .as_u64()
            .map(|value| value as usize)
            .ok_or_else(|| NativeError::Tool(format!("{key}: Expected integer >= 0"))),
    }
}

fn validate_path(value: &str) -> NativeResult<()> {
    if value.is_empty()
        || utf16_len(value) > 512
        || Path::new(value).is_absolute()
        || value.contains('\\')
        || value.split('/').any(|part| part == "..")
    {
        return Err(NativeError::Tool(
            "Use a workspace-relative path without traversal, absolute paths or backslashes."
                .to_string(),
        ));
    }
    Ok(())
}

fn permitted(file: &str) -> bool {
    !file.split('/').any(|part| {
        matches!(part, ".git" | ".ads" | "node_modules" | "dist")
            || (part.starts_with(".env") && !part.ends_with(".example"))
            || part.to_ascii_lowercase().ends_with(".pem")
            || part.to_ascii_lowercase().ends_with(".key")
    })
}

fn diff_page(offset: usize, diff: &str, total: usize) -> NativeResult<(String, usize)> {
    if offset > total {
        return Err(NativeError::Tool(
            "Page offset is outside the evidence. Restart at offset=0 with the same query and path_pattern."
                .to_string(),
        ));
    }
    let start_byte = byte_index_for_utf16(diff, offset);
    let mut content_units = 0usize;
    let mut end_byte = start_byte;
    for (relative, character) in diff[start_byte..].char_indices() {
        let width = character.len_utf16();
        if content_units + width > DIFF_PAGE_CHARS {
            break;
        }
        content_units += width;
        end_byte = start_byte + relative + character.len_utf8();
    }
    let mut content = &diff[start_byte..end_byte];
    loop {
        let output = encode_page(offset, content, total)?;
        if utf16_len(&output) <= MAX_OUTPUT {
            return Ok((output, offset + utf16_len(content)));
        }
        match content.char_indices().next_back() {
            Some((index, _)) => content = &content[..index],
            None => return Ok((output, offset)),
        }
    }
}

fn encode_page(offset: usize, content: &str, total: usize) -> NativeResult<String> {
    if offset > total {
        return Err(NativeError::Tool(
            "Page offset is outside the evidence. Restart at offset=0 with the same query and path_pattern."
                .to_string(),
        ));
    }
    let next = offset + utf16_len(content);
    serde_json::to_string(&json!({
        "offset": offset,
        "content": content,
        "next_offset": next,
        "done": next == total,
        "total_chars": total,
    }))
    .map_err(|error| NativeError::Io(error.to_string()))
}

fn rejection(message: &str) -> String {
    format!("Inspection request rejected: {message}")
}

fn truncate_output(output: String) -> String {
    if utf16_len(&output) > MAX_OUTPUT {
        format!(
            "{}\n[Output truncated.]",
            truncate_utf16(&output, MAX_OUTPUT)
        )
    } else {
        output
    }
}

fn byte_index_for_utf16(value: &str, target: usize) -> usize {
    let mut units = 0usize;
    for (index, character) in value.char_indices() {
        if units >= target {
            return index;
        }
        let width = character.len_utf16();
        if units + width > target {
            return index;
        }
        units += width;
    }
    value.len()
}

fn truncate_utf16(value: &str, max_units: usize) -> &str {
    if utf16_len(value) <= max_units {
        return value;
    }
    let index = byte_index_for_utf16(value, max_units).min(value.len());
    &value[..index]
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn commit_hash_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"^(?:[a-f0-9]{40}|[a-f0-9]{64})$").expect("commit regex"))
}

fn snapshot_entry_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?s)^(100644|100755) blob ([a-f0-9]+)\s+(\d+)\t(.+)$")
            .expect("snapshot entry regex")
    })
}

fn safe_snapshot_path(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.contains('\\')
        && !value.contains('\0')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(unix)]
fn create_snapshot_symlink(target: &[u8], path: &Path) -> NativeResult<()> {
    use std::os::unix::ffi::OsStrExt;

    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path)
        .map_err(|error| NativeError::Io(error.to_string()))
}

#[cfg(not(unix))]
fn create_snapshot_symlink(_target: &[u8], _path: &Path) -> NativeResult<()> {
    Err(NativeError::Io(
        "This platform cannot materialize reviewed symbolic links safely.".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repository: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(arguments)
            .current_dir(repository)
            .output()
            .expect("git command");
        assert!(
            output.status.success(),
            "git {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn verification_command_applies_process_limits() {
        let snapshot_root = Path::new("/tmp/ads-review-test/workspace");
        let working_directory = Path::new("/tmp/ads-review-test/workspace");
        let home_directory = Path::new("/tmp/ads-review-test/home");
        let temp_directory = Path::new("/tmp/ads-review-test/tmp");
        let command = verification_command_with_limits(
            snapshot_root,
            working_directory,
            home_directory,
            temp_directory,
            "cargo",
            &[],
            &VerificationPrograms::default(),
            VerificationResourceLimits::desired(),
        )
        .expect("verification command");
        let arguments = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(command.as_std().get_program(), "prlimit");
        assert!(arguments.windows(5).any(|window| {
            window
                == [
                    "--cpu=1800:1800",
                    "--as=68719476736:68719476736",
                    "--nproc=512:512",
                    "--fsize=1073741824:1073741824",
                    "--",
                ]
        }));
        assert!(arguments.iter().any(|argument| argument == "/bin/sh"));
        assert!(arguments.iter().any(|argument| argument == "cargo"));
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.starts_with("--unshare"))
        );

        let envs = command
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            envs.get("HOME").map(String::as_str),
            Some("/tmp/ads-review-test/home")
        );
        assert_eq!(
            envs.get("TMPDIR").map(String::as_str),
            Some("/tmp/ads-review-test/tmp")
        );
        assert_eq!(
            envs.get("NPM_CONFIG_OFFLINE").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            envs.get("NPM_CONFIG_UPDATE_NOTIFIER").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            envs.get("PYTHONDONTWRITEBYTECODE").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn verification_resource_limits_clamp_to_inherited_hard_limits() {
        let clamped = VerificationResourceLimits::desired().clamp_to(InheritedHardLimits {
            cpu_seconds: Some(600),
            address_space_bytes: Some(4 * 1024 * 1024 * 1024),
            process_count: Some(256),
            file_bytes: Some(64 * 1024 * 1024),
        });
        assert_eq!(
            clamped,
            VerificationResourceLimits {
                cpu_seconds: 600,
                address_space_bytes: 4 * 1024 * 1024 * 1024,
                process_count: 256,
                file_bytes: 64 * 1024 * 1024,
            }
        );

        let unclamped = VerificationResourceLimits::desired().clamp_to(InheritedHardLimits {
            cpu_seconds: Some(3600),
            address_space_bytes: None,
            process_count: Some(4096),
            file_bytes: None,
        });
        assert_eq!(unclamped, VerificationResourceLimits::desired());

        let snapshot_root = Path::new("/tmp/ads-review-test/workspace");
        let command = verification_command_with_limits(
            snapshot_root,
            snapshot_root,
            Path::new("/tmp/ads-review-test/home"),
            Path::new("/tmp/ads-review-test/tmp"),
            "true",
            &[],
            &VerificationPrograms::default(),
            clamped,
        )
        .expect("clamped verification command");
        let arguments = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(arguments.windows(5).any(|window| {
            window
                == [
                    "--cpu=600:600",
                    "--as=4294967296:4294967296",
                    "--nproc=256:256",
                    "--fsize=67108864:67108864",
                    "--",
                ]
        }));
    }

    #[test]
    fn build_verification_path_prepends_package_and_ancestor_local_bins_before_host() {
        let dir = tempfile::tempdir().expect("tempdir");
        let snapshot_root = dir.path().join("workspace");
        let client_dir = snapshot_root.join("client");
        let root_node_bin = snapshot_root.join("node_modules/.bin");
        let client_node_bin = client_dir.join("node_modules/.bin");
        let client_venv_bin = client_dir.join(".venv/bin");
        let cargo_bin = dir.path().join("cargo/bin");
        fs::create_dir_all(&root_node_bin).expect("root node bin");
        fs::create_dir_all(&client_node_bin).expect("client node bin");
        fs::create_dir_all(&client_venv_bin).expect("client venv bin");
        fs::create_dir_all(&cargo_bin).expect("cargo bin");

        let host_path = std::env::join_paths([Path::new("/usr/local/bin"), Path::new("/usr/bin")])
            .expect("host path");
        let (path_value, virtual_env) = build_verification_path(
            &snapshot_root,
            &client_dir,
            Some(host_path.as_os_str()),
            Some(&cargo_bin),
        );
        let entries: Vec<PathBuf> = std::env::split_paths(&path_value).collect();
        assert_eq!(entries[0], client_node_bin);
        assert_eq!(entries[1], client_venv_bin);
        assert_eq!(entries[2], root_node_bin);
        assert_eq!(entries[3], cargo_bin);
        assert_eq!(entries[4], PathBuf::from("/usr/local/bin"));
        assert_eq!(entries[5], PathBuf::from("/usr/bin"));
        assert_eq!(virtual_env, Some(client_dir.join(".venv")));
    }

    #[tokio::test]
    async fn verification_success_path_executes_the_exact_snapshot_under_hard_limits() {
        let directory = tempfile::tempdir().expect("test directory");
        let repository = directory.path().join("repository");
        fs::create_dir(&repository).expect("repository directory");
        fs::write(repository.join("source.txt"), "line one\nline two\n").expect("source");
        git(&repository, &["init", "-q"]);
        git(&repository, &["add", "-A"]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Reviewer Test",
                "-c",
                "user.email=reviewer@example.com",
                "commit",
                "-q",
                "-m",
                "test snapshot",
            ],
        );
        let commit = git(&repository, &["rev-parse", "HEAD"]);
        fs::write(repository.join("source.txt"), "mutable checkout\n").expect("dirty checkout");
        let mut inspection =
            ReviewerInspectionTools::new(&repository, commit, Cancellation::new(), None)
                .expect("inspection tools");
        let report = Arc::new(Mutex::new(ReviewVerificationReport::default()));
        inspection = inspection.with_verification_report(report.clone());

        let output = inspection
            .execute(&NativeToolCall::new(
                "verification",
                "run_verification",
                json!({
                    "executable": "sh",
                    "args": [
                        "-c",
                        "if IFS= read -r input; then exit 1; fi; prlimit --pid $$ --cpu --as --nproc --fsize; grep -F -q 'line one' source.txt"
                    ]
                })
                .to_string(),
            ))
            .await
            .expect("verification call");
        let output: Value = serde_json::from_str(&output).expect("tool response");
        let report = report.lock().expect("verification report");
        let command = report.commands.first().expect("verification command");
        assert!(command.started, "selected executable started: {output}");
        assert_eq!(command.exit_code, 0, "command output: {:?}", command.output);
        let expected = VerificationResourceLimits::resolve();
        assert!(
            command
                .output
                .as_deref()
                .unwrap_or_default()
                .contains(&expected.cpu_seconds.to_string())
        );
        assert!(
            command
                .output
                .as_deref()
                .unwrap_or_default()
                .contains(&expected.address_space_bytes.to_string())
        );
        assert!(
            command
                .output
                .as_deref()
                .unwrap_or_default()
                .contains(&expected.process_count.to_string())
        );
        assert!(
            command
                .output
                .as_deref()
                .unwrap_or_default()
                .contains(&expected.file_bytes.to_string())
        );
        assert!(!inspection.has_unavailable_verification());
        assert_eq!(output["exitCode"].as_i64(), Some(0));
    }

    #[test]
    fn snapshot_paths_cannot_escape_the_workspace() {
        assert!(safe_snapshot_path("rust-server/src/lib.rs"));
        assert!(!safe_snapshot_path("../outside"));
        assert!(!safe_snapshot_path("/etc/passwd"));
        assert!(!safe_snapshot_path("src//file.rs"));
        assert!(!safe_snapshot_path("src\\file.rs"));
    }

    #[tokio::test]
    async fn materializes_exact_blobs_without_archive_attributes_or_worktree_changes() {
        let temporary = tempfile::tempdir().expect("temporary repository");
        let repository = temporary.path();
        git(repository, &["init", "-q"]);
        git(repository, &["config", "user.name", "Reviewer Test"]);
        git(
            repository,
            &["config", "user.email", "reviewer@example.com"],
        );
        fs::write(
            repository.join(".gitattributes"),
            "ignored.txt export-ignore\nsubstituted.txt export-subst\n",
        )
        .expect("attributes");
        fs::write(repository.join("ignored.txt"), "tracked but not archived\n")
            .expect("export-ignore file");
        fs::write(repository.join("substituted.txt"), "$Format:%H$\n").expect("export-subst file");
        fs::write(repository.join("target.txt"), "pinned source\n").expect("target file");
        #[cfg(unix)]
        std::os::unix::fs::symlink("target.txt", repository.join("link.txt"))
            .expect("symbolic link");
        git(repository, &["add", "-A"]);
        git(repository, &["commit", "-q", "-m", "snapshot"]);
        let commit = git(repository, &["rev-parse", "HEAD"]);

        fs::write(repository.join("substituted.txt"), "mutable checkout\n")
            .expect("dirty working tree");
        let mut inspection =
            ReviewerInspectionTools::new(repository, commit, Cancellation::new(), None)
                .expect("inspection tools");
        let snapshot = inspection
            .materialize_verification_snapshot()
            .await
            .expect("exact snapshot");

        assert_eq!(
            fs::read_to_string(snapshot.join("ignored.txt")).expect("export-ignore file"),
            "tracked but not archived\n"
        );
        assert_eq!(
            fs::read_to_string(snapshot.join("substituted.txt")).expect("export-subst file"),
            "$Format:%H$\n"
        );
        assert_eq!(
            fs::read_to_string(snapshot.join("target.txt")).expect("target file"),
            "pinned source\n"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::read_to_string(snapshot.join("link.txt")).expect("symbolic link"),
            "pinned source\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_untracked_node_modules_with_cache_isolation_and_blocks_escapes() {
        let outer = tempfile::tempdir().expect("outer dir");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("secret.txt"), "outside-secret\n").expect("outside secret");

        let repository = outer.path().join("repo");
        fs::create_dir_all(repository.join("client/src")).expect("client src");
        fs::create_dir_all(repository.join("packages/shared")).expect("shared pkg");
        fs::create_dir_all(repository.join("tracked-pkg/node_modules/pinned")).expect("tracked nm");
        fs::create_dir_all(repository.join("escape-pkg")).expect("escape pkg");
        fs::write(repository.join(".gitignore"), "client/node_modules/\nescape-pkg/node_modules/\n")
            .expect("gitignore");
        fs::write(repository.join("client/src/app.js"), "export const v = 'committed';\n")
            .expect("app.js");
        fs::write(
            repository.join("packages/shared/index.js"),
            "export const shared = 'committed-shared';\n",
        )
        .expect("shared index");
        fs::write(
            repository.join("tracked-pkg/node_modules/pinned/index.js"),
            "module.exports = 'pinned';\n",
        )
        .expect("pinned nm");
        fs::write(repository.join("escape-pkg/package.json"), "{}\n").expect("escape pkg json");

        git(&repository, &["init", "-q"]);
        git(&repository, &["config", "user.name", "Reviewer Test"]);
        git(
            &repository,
            &["config", "user.email", "reviewer@example.com"],
        );
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-q", "-m", "initial"]);
        let commit = git(&repository, &["rev-parse", "HEAD"]);

        // Dirty working-tree edits to tracked files must never leak into the snapshot.
        fs::write(repository.join("client/src/app.js"), "export const v = 'dirty';\n")
            .expect("dirty app");
        fs::write(
            repository.join("packages/shared/index.js"),
            "export const shared = 'dirty-shared';\n",
        )
        .expect("dirty shared");

        // Untracked gitignored client/node_modules with regular dep, pnpm-style root store
        // symlink, workspace symlink, escaping symlink, and ephemeral .vite cache.
        fs::create_dir_all(repository.join("node_modules/.pnpm/vue@3/node_modules/vue"))
            .expect("pnpm store");
        fs::write(
            repository.join("node_modules/.pnpm/vue@3/node_modules/vue/index.js"),
            "export const vue = 'pnpm-root-store';\n",
        )
        .expect("pnpm vue");
        fs::create_dir_all(repository.join("client/node_modules/dep")).expect("dep dir");
        fs::write(
            repository.join("client/node_modules/dep/index.js"),
            "module.exports = 42;\n",
        )
        .expect("dep index");
        std::os::unix::fs::symlink(
            "../../node_modules/.pnpm/vue@3/node_modules/vue",
            repository.join("client/node_modules/vue"),
        )
        .expect("pnpm workspace symlink");
        fs::create_dir_all(repository.join("client/node_modules/.vite")).expect("vite cache");
        fs::write(
            repository.join("client/node_modules/.vite/host.txt"),
            "host-cache\n",
        )
        .expect("host vite cache");
        fs::create_dir_all(repository.join("client/node_modules/@ads")).expect("scope dir");
        std::os::unix::fs::symlink(
            repository.join("packages/shared"),
            repository.join("client/node_modules/@ads/shared"),
        )
        .expect("workspace symlink");
        std::os::unix::fs::symlink(
            &outside,
            repository.join("client/node_modules/escape-dep"),
        )
        .expect("escape dep symlink");
        std::os::unix::fs::symlink(
            &outside,
            repository.join("client/node_modules/@ads/escape-scoped"),
        )
        .expect("escape scoped symlink");

        // Extra untracked file under a tracked node_modules dir must NOT be linked/merged.
        fs::write(
            repository.join("tracked-pkg/node_modules/dirty.js"),
            "dirty\n",
        )
        .expect("dirty tracked nm");

        // Top-level node_modules symlink escaping workspace must NOT be linked.
        std::os::unix::fs::symlink(&outside, repository.join("escape-pkg/node_modules"))
            .expect("escape pkg nm symlink");

        let mut inspection =
            ReviewerInspectionTools::new(&repository, commit, Cancellation::new(), None)
                .expect("inspection tools");
        let snapshot = inspection
            .materialize_verification_snapshot()
            .await
            .expect("snapshot");

        // Exact committed files are preserved.
        assert_eq!(
            fs::read_to_string(snapshot.join("client/src/app.js")).expect("snap app"),
            "export const v = 'committed';\n"
        );
        // Untracked third-party dep and pnpm root-store symlink are available.
        assert_eq!(
            fs::read_to_string(snapshot.join("client/node_modules/dep/index.js")).expect("dep"),
            "module.exports = 42;\n"
        );
        assert_eq!(
            fs::read_to_string(snapshot.join("client/node_modules/vue/index.js")).expect("pnpm dep"),
            "export const vue = 'pnpm-root-store';\n"
        );
        // Ephemeral .vite cache is NOT linked from the host workspace, and writes stay disposable.
        assert!(!snapshot.join("client/node_modules/.vite").exists());
        fs::create_dir_all(snapshot.join("client/node_modules/.vite")).expect("snap vite");
        fs::write(
            snapshot.join("client/node_modules/.vite/snap-only.txt"),
            "ephemeral\n",
        )
        .expect("write snap vite");
        assert!(!repository.join("client/node_modules/.vite/snap-only.txt").exists());
        assert!(repository.join("client/node_modules/.vite/host.txt").exists());

        // Scoped workspace symlink redirects to the committed snapshot copy, not dirty checkout.
        assert_eq!(
            fs::read_to_string(snapshot.join("client/node_modules/@ads/shared/index.js"))
                .expect("redirected workspace dep"),
            "export const shared = 'committed-shared';\n"
        );
        // Escaping symlinks are never exposed in the snapshot.
        assert!(fs::symlink_metadata(snapshot.join("client/node_modules/escape-dep")).is_err());
        assert!(
            fs::symlink_metadata(snapshot.join("client/node_modules/@ads/escape-scoped")).is_err()
        );
        assert!(fs::symlink_metadata(snapshot.join("escape-pkg/node_modules")).is_err());

        // Tracked node_modules is never shadowed or merged with untracked disk files.
        assert_eq!(
            fs::read_to_string(snapshot.join("tracked-pkg/node_modules/pinned/index.js"))
                .expect("pinned"),
            "module.exports = 'pinned';\n"
        );
        assert!(!snapshot.join("tracked-pkg/node_modules/dirty.js").exists());

        // Attempting to use a linked dependency directory as working_directory is rejected.
        let output = inspection
            .execute(&NativeToolCall::new(
                "escape-cwd",
                "run_verification",
                json!({
                    "executable": "true",
                    "args": [],
                    "working_directory": "client/node_modules"
                })
                .to_string(),
            ))
            .await
            .expect("tool response");
        let output: Value = serde_json::from_str(&output).expect("json");
        assert_eq!(output["started"].as_bool(), Some(false));
        assert!(
            output["output"]
                .as_str()
                .unwrap_or_default()
                .contains("linked dependency directory")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sanitizes_nested_and_transitive_symlinks_inside_node_modules_and_venvs() {
        let outer = tempfile::tempdir().expect("outer dir");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("secret.txt"), "outside-secret\n").expect("outside secret");

        let repository = outer.path().join("repo");
        fs::create_dir_all(repository.join("client/src")).expect("client src");
        fs::create_dir_all(repository.join("src")).expect("src");
        fs::write(repository.join(".gitignore"), "node_modules/\n.venv/\n").expect("gitignore");
        fs::write(
            repository.join("client/src/app.js"),
            "export const v = 'committed';\n",
        )
        .expect("committed app");
        fs::write(repository.join("src/app.py"), "VALUE = 'committed-py'\n")
            .expect("committed py");

        git(&repository, &["init", "-q"]);
        git(&repository, &["config", "user.name", "Reviewer Test"]);
        git(
            &repository,
            &["config", "user.email", "reviewer@example.com"],
        );
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-q", "-m", "initial"]);
        let commit = git(&repository, &["rev-parse", "HEAD"]);

        // Dirty working-tree edits and untracked workspace files must never be exposed.
        fs::write(
            repository.join("client/src/app.js"),
            "export const v = 'dirty';\n",
        )
        .expect("dirty app");
        fs::write(repository.join("src/app.py"), "VALUE = 'dirty-py'\n").expect("dirty py");
        fs::write(repository.join("client/untracked.js"), "untracked\n").expect("untracked");

        // Regular package directory with deeply nested escaping, dirty-source, untracked,
        // .git, dangling, and transitive-alias symlinks.
        let pkg_nested = repository.join("client/node_modules/nested-pkg/lib/deep");
        fs::create_dir_all(&pkg_nested).expect("pkg nested");
        fs::create_dir_all(repository.join("client/node_modules/nested-pkg/clean"))
            .expect("pkg clean");
        fs::write(
            repository.join("client/node_modules/nested-pkg/clean/ok.js"),
            "module.exports = 'ok';\n",
        )
        .expect("clean file");
        fs::write(pkg_nested.join("safe.js"), "module.exports = 'safe';\n").expect("safe file");
        std::os::unix::fs::symlink(outside.join("secret.txt"), pkg_nested.join("escape.txt"))
            .expect("nested escape symlink");
        std::os::unix::fs::symlink(
            repository.join("client/src/app.js"),
            pkg_nested.join("dirty-tracked.js"),
        )
        .expect("nested dirty tracked symlink");
        std::os::unix::fs::symlink(
            repository.join("client/untracked.js"),
            pkg_nested.join("untracked-link.js"),
        )
        .expect("nested untracked symlink");
        std::os::unix::fs::symlink(
            repository.join(".git/config"),
            pkg_nested.join("git-config"),
        )
        .expect("nested git config symlink");
        std::os::unix::fs::symlink("does-not-exist", pkg_nested.join("dangling"))
            .expect("nested dangling symlink");
        std::os::unix::fs::symlink(
            repository.join("client/node_modules"),
            pkg_nested.join("root-loop"),
        )
        .expect("root loop symlink");

        // Transitive alias package pointing to `nested-pkg` must also be sanitized.
        let alias_sub = repository.join("client/node_modules/alias-pkg/sub");
        fs::create_dir_all(&alias_sub).expect("alias sub");
        std::os::unix::fs::symlink(
            repository.join("client/node_modules/nested-pkg"),
            alias_sub.join("target"),
        )
        .expect("transitive alias symlink");

        // Virtualenv with legitimate host interpreter symlink + nested escaping & dirty symlinks.
        let venv_bin = repository.join(".venv/bin");
        let venv_site = repository.join(".venv/lib/python3/site-packages/demo");
        fs::create_dir_all(&venv_bin).expect("venv bin");
        fs::create_dir_all(&venv_site).expect("venv site");
        fs::write(venv_site.join("__init__.py"), "OK = True\n").expect("site init");
        std::os::unix::fs::symlink("/bin/sh", venv_bin.join("python3"))
            .expect("interpreter symlink");
        std::os::unix::fs::symlink(outside.join("secret.txt"), venv_bin.join("evil"))
            .expect("venv bin escape");
        std::os::unix::fs::symlink(outside.join("secret.txt"), venv_site.join("escape.txt"))
            .expect("venv site escape");
        std::os::unix::fs::symlink(
            repository.join("src/app.py"),
            venv_site.join("dirty_app.py"),
        )
        .expect("venv site dirty symlink");

        let mut inspection =
            ReviewerInspectionTools::new(&repository, commit, Cancellation::new(), None)
                .expect("inspection tools");
        let snapshot = inspection
            .materialize_verification_snapshot()
            .await
            .expect("snapshot");

        // Safe sibling files remain accessible; clean subdirectories link directly.
        assert_eq!(
            fs::read_to_string(snapshot.join("client/node_modules/nested-pkg/clean/ok.js"))
                .expect("clean ok"),
            "module.exports = 'ok';\n"
        );
        assert_eq!(
            fs::read_to_string(snapshot.join("client/node_modules/nested-pkg/lib/deep/safe.js"))
                .expect("safe file"),
            "module.exports = 'safe';\n"
        );
        // Nested escaping, untracked, .git, dangling, and root-loop symlinks are stripped.
        for stripped in [
            "client/node_modules/nested-pkg/lib/deep/escape.txt",
            "client/node_modules/nested-pkg/lib/deep/untracked-link.js",
            "client/node_modules/nested-pkg/lib/deep/git-config",
            "client/node_modules/nested-pkg/lib/deep/dangling",
            "client/node_modules/nested-pkg/lib/deep/root-loop",
            "client/node_modules/alias-pkg/sub/target/lib/deep/escape.txt",
            "client/node_modules/alias-pkg/sub/target/lib/deep/untracked-link.js",
            ".venv/bin/evil",
            ".venv/lib/python3/site-packages/demo/escape.txt",
        ] {
            assert!(
                fs::symlink_metadata(snapshot.join(stripped)).is_err(),
                "unsafe nested symlink must be stripped: {stripped}"
            );
        }
        // Nested workspace-source symlinks redirect strictly to committed snapshot content.
        assert_eq!(
            fs::read_to_string(
                snapshot.join("client/node_modules/nested-pkg/lib/deep/dirty-tracked.js")
            )
            .expect("redirected nested tracked"),
            "export const v = 'committed';\n"
        );
        assert_eq!(
            fs::read_to_string(
                snapshot.join("client/node_modules/alias-pkg/sub/target/lib/deep/dirty-tracked.js")
            )
            .expect("redirected transitive tracked"),
            "export const v = 'committed';\n"
        );
        assert_eq!(
            fs::read_to_string(snapshot.join(".venv/lib/python3/site-packages/demo/dirty_app.py"))
                .expect("redirected venv tracked"),
            "VALUE = 'committed-py'\n"
        );
        // Legitimate host interpreter symlink and clean venv packages remain usable.
        assert!(snapshot.join(".venv/bin/python3").exists());
        assert_eq!(
            fs::read_to_string(snapshot.join(".venv/lib/python3/site-packages/demo/__init__.py"))
                .expect("venv init"),
            "OK = True\n"
        );
    }
}
