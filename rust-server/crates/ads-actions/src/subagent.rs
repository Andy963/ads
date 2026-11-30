use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ads_native::{ActionToolContext, ActionTools, ActionToolsFactory, NativeError};
use ads_reviewer::{
    IssueVerdictCommentInput, IssueVerdictStatus, ReviewCaptureOptions, ReviewDefect,
    ReviewSubagentStep, ReviewVerdict, ReviewVerdictStatus, ReviewVerificationReport,
    build_issue_verdict_comment, capture_review_payload_async,
};
use ads_runtime::{LaneTurn, LaneTurnKind, PromptRunContext};
use ads_state::{
    ROLE_REVIEWER, StateDb, WEB_ACOPILOT_NAMESPACE, get_default_role_profile,
    get_role_profile_agent,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use crate::defaults::{
    default_publisher, default_reviewer_runner, resolve_reviewer_idle_timeout,
    resolve_reviewer_max_duration,
};
use crate::dispatch::canonical_project_id;
use crate::queue::{resolve_issue_url, review_key};
use crate::resolver::default_target_resolver;
use crate::types::{
    IssueCommentPublisher, IssueCommentRequest, ResolveReviewRequest, ResolvedReview, ReviewError,
    ReviewerRequest, ReviewerRunner, TargetResolver,
};

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub struct ReviewerSubagentOptions {
    pub target_resolver: Option<TargetResolver>,
    pub reviewer: Option<ReviewerRunner>,
    pub publisher: Option<IssueCommentPublisher>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentTargetSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentSnapshot {
    pub id: String,
    pub role: String,
    pub title: String,
    pub status: String,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<SubagentTargetSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defects: Vec<ReviewDefect>,
    #[serde(default)]
    pub steps: Vec<ReviewSubagentStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_comment_published: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_comment_error: Option<String>,
}

struct SubagentEmitter {
    client_message_id: String,
    prompt_context: PromptRunContext,
    revision: AtomicU64,
    state: Mutex<SubagentSnapshot>,
}

impl SubagentEmitter {
    fn new(
        subagent_id: String,
        client_message_id: String,
        prompt_context: PromptRunContext,
        runtime_id: Option<String>,
        model_id: Option<String>,
        started_at: i64,
    ) -> Arc<Self> {
        Arc::new(Self {
            client_message_id,
            prompt_context,
            revision: AtomicU64::new(0),
            state: Mutex::new(SubagentSnapshot {
                id: subagent_id,
                role: "reviewer".to_string(),
                title: "Reviewer Subagent".to_string(),
                status: "running".to_string(),
                started_at,
                completed_at: None,
                elapsed_ms: None,
                runtime_id,
                model_id,
                target: None,
                summary: Some("Resolving pull request target...".to_string()),
                defects: Vec::new(),
                steps: Vec::new(),
                issue_comment_published: None,
                issue_comment_error: None,
            }),
        })
    }

    fn update_and_emit<F>(&self, mutate: F)
    where
        F: FnOnce(&mut SubagentSnapshot),
    {
        let snapshot = {
            let mut guard = self.state.lock().expect("subagent snapshot lock");
            mutate(&mut guard);
            guard.clone()
        };
        let rev = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let ts = now_ms();
        self.prompt_context.emit(json!({
            "type": "subagent",
            "eventId": format!("subagent:{}", snapshot.id),
            "revision": rev,
            "clientMessageId": self.client_message_id,
            "subagent": snapshot,
            "ts": ts,
        }));
    }

    fn upsert_step(&self, step: ReviewSubagentStep) {
        self.update_and_emit(|snapshot| {
            if let Some(existing) = snapshot.steps.iter_mut().find(|item| item.id == step.id) {
                let preserved_started = existing.started_at;
                *existing = step;
                if existing.started_at.is_none() {
                    existing.started_at = preserved_started;
                }
            } else {
                snapshot.steps.push(step);
            }
            if snapshot.status == "running" {
                if let Some(active) = snapshot
                    .steps
                    .iter()
                    .rev()
                    .find(|item| item.status == "running")
                    .or_else(|| snapshot.steps.last())
                {
                    snapshot.summary = Some(active.title.clone());
                }
            }
        });
    }
}

pub struct ReviewerSubagentRunner {
    db: StateDb,
    target_resolver: TargetResolver,
    reviewer: ReviewerRunner,
    publisher: IssueCommentPublisher,
}

impl ReviewerSubagentRunner {
    pub fn new(db: StateDb, options: ReviewerSubagentOptions) -> Self {
        let reviewer = options.reviewer.unwrap_or_else(|| {
            default_reviewer_runner(
                db.clone(),
                resolve_reviewer_idle_timeout(),
                resolve_reviewer_max_duration(),
            )
        });
        Self {
            db,
            target_resolver: options.target_resolver.unwrap_or_else(default_target_resolver),
            reviewer,
            publisher: options.publisher.unwrap_or_else(default_publisher),
        }
    }

    pub async fn run_for_turn(
        &self,
        entry: &LaneTurn,
        tool_ctx: ActionToolContext,
        arguments: Value,
    ) -> Result<Value, NativeError> {
        let started_at = now_ms();
        let subagent_id = format!("reviewer-{}", Uuid::new_v4().simple());
        let (profile_id, runtime_id, model_id) = self.resolve_reviewer_metadata();
        let emitter = SubagentEmitter::new(
            subagent_id.clone(),
            entry.client_message_id.clone(),
            tool_ctx.prompt_context.clone(),
            runtime_id,
            model_id,
            started_at,
        );

        let resolve_step_id = format!("{subagent_id}:resolve");
        emitter.upsert_step(ReviewSubagentStep {
            id: resolve_step_id.clone(),
            kind: "target".to_string(),
            title: "Resolve PR target & pinned commits".to_string(),
            status: "running".to_string(),
            detail: None,
            output: None,
            exit_code: None,
            started_at: Some(started_at),
            completed_at: None,
        });

        if tool_ctx.cancellation.is_cancelled() {
            return self
                .finish_cancelled(&emitter, &subagent_id, started_at, None)
                .map_err(NativeError::from);
        }

        let repo_path = resolve_repo_root(Path::new(&entry.workspace_root)).await;
        let branch = current_branch(&repo_path).await;
        let project_id = canonical_project_id(&entry.session_id, Some(&repo_path));

        let resolved = match (self.target_resolver)(ResolveReviewRequest {
            project_id: project_id.clone(),
            repo_path: repo_path.clone(),
            auth_user_id: entry.auth_user_id.clone(),
            branch: branch.clone(),
            pr_number: None,
        })
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                let message = error.to_string();
                let is_incomplete = matches!(error, ReviewError::Incomplete(_));
                emitter.upsert_step(ReviewSubagentStep {
                    id: resolve_step_id,
                    kind: "target".to_string(),
                    title: "Resolve PR target & pinned commits".to_string(),
                    status: "failed".to_string(),
                    detail: branch.as_deref().map(|b| format!("branch: {b}")),
                    output: Some(message.clone()),
                    exit_code: None,
                    started_at: Some(started_at),
                    completed_at: Some(now_ms()),
                });
                return Ok(self.finish_operational(
                    &emitter,
                    &subagent_id,
                    started_at,
                    None,
                    if is_incomplete {
                        IssueVerdictStatus::Incomplete
                    } else {
                        IssueVerdictStatus::Error
                    },
                    &message,
                    None,
                    None,
                ));
            }
        };

        let issue_id = resolved.target.issue.id.unwrap_or_default();
        let issue_title = resolved.target.issue.title.clone();
        let issue_url = resolve_issue_url(
            Some(&resolved.pr_url),
            &resolved.repo_path,
            issue_id,
        )
        .await;
        let base_sha = resolved.target.base_commit.clone();
        let head_sha = resolved.target.head_commit.clone();
        let expected_key = review_key(&resolved);

        let target_snapshot = SubagentTargetSnapshot {
            issue_id: (issue_id > 0).then_some(issue_id),
            issue_title: (!issue_title.trim().is_empty()).then_some(issue_title.clone()),
            issue_url: issue_url.clone(),
            pr_number: (resolved.pr_number > 0).then_some(resolved.pr_number),
            pr_url: (!resolved.pr_url.trim().is_empty()).then_some(resolved.pr_url.clone()),
            branch: Some(resolved.branch.clone()),
            base_sha: base_sha.clone(),
            head_sha: head_sha.clone(),
        };

        let resolve_detail = format!(
            "PR #{} · Issue #{} · {}..{}",
            resolved.pr_number,
            issue_id,
            short_sha(base_sha.as_deref().unwrap_or("")),
            short_sha(head_sha.as_deref().unwrap_or("")),
        );
        emitter.update_and_emit(|snapshot| {
            snapshot.title = if resolved.pr_number > 0 && issue_id > 0 {
                format!("Reviewer · PR #{} / Issue #{}", resolved.pr_number, issue_id)
            } else if resolved.pr_number > 0 {
                format!("Reviewer · PR #{}", resolved.pr_number)
            } else {
                format!("Reviewer · {}", resolved.branch)
            };
            snapshot.target = Some(target_snapshot.clone());
        });
        emitter.upsert_step(ReviewSubagentStep {
            id: resolve_step_id,
            kind: "target".to_string(),
            title: "Resolve PR target & pinned commits".to_string(),
            status: "completed".to_string(),
            detail: Some(resolve_detail),
            output: None,
            exit_code: None,
            started_at: Some(started_at),
            completed_at: Some(now_ms()),
        });

        if tool_ctx.cancellation.is_cancelled() {
            return self
                .finish_cancelled(&emitter, &subagent_id, started_at, Some(&target_snapshot))
                .map_err(NativeError::from);
        }

        // Capture pinned diff & context evidence.
        let capture_step_id = format!("{subagent_id}:capture");
        let capture_started = now_ms();
        emitter.upsert_step(ReviewSubagentStep {
            id: capture_step_id.clone(),
            kind: "inspection".to_string(),
            title: "Capture pinned diff & context snapshot".to_string(),
            status: "running".to_string(),
            detail: None,
            output: None,
            exit_code: None,
            started_at: Some(capture_started),
            completed_at: None,
        });

        let mut payload = capture_review_payload_async(
            &resolved.target,
            &resolved.repo_path,
            &ReviewCaptureOptions {
                require_pinned_evidence: true,
                verification_report: None,
                diff_override: None,
            },
        )
        .await;
        if let Some(rework) = arguments.get("rework").filter(|v| !v.is_null()) {
            payload.rework_declaration = Some(rework.clone());
        } else if let Some(notes) = arguments
            .get("notes")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            payload.rework_declaration = Some(json!({ "notes": notes }));
        }

        let evidence_ok = payload.diff_capture_error.is_none()
            && payload.diff_range.as_ref().is_some_and(|range| {
                range.base_commit.as_deref() == base_sha.as_deref()
                    && range.head_commit.as_deref() == head_sha.as_deref()
            });
        if !evidence_ok {
            let reason = payload
                .diff_capture_error
                .clone()
                .unwrap_or_else(|| {
                    "Reviewer evidence did not remain pinned to the exact PR base/head commits."
                        .to_string()
                });
            emitter.upsert_step(ReviewSubagentStep {
                id: capture_step_id,
                kind: "inspection".to_string(),
                title: "Capture pinned diff & context snapshot".to_string(),
                status: "failed".to_string(),
                detail: None,
                output: Some(reason.clone()),
                exit_code: None,
                started_at: Some(capture_started),
                completed_at: Some(now_ms()),
            });
            return Ok(self.finish_operational(
                &emitter,
                &subagent_id,
                started_at,
                Some(&target_snapshot),
                IssueVerdictStatus::Incomplete,
                &reason,
                None,
                None,
            ));
        }

        emitter.upsert_step(ReviewSubagentStep {
            id: capture_step_id,
            kind: "inspection".to_string(),
            title: "Capture pinned diff & context snapshot".to_string(),
            status: "completed".to_string(),
            detail: payload.diff_stat.as_deref().map(|stat| {
                stat.lines()
                    .last()
                    .unwrap_or(stat)
                    .trim()
                    .to_string()
            }),
            output: None,
            exit_code: None,
            started_at: Some(capture_started),
            completed_at: Some(now_ms()),
        });

        if tool_ctx.cancellation.is_cancelled() {
            return self
                .finish_cancelled(&emitter, &subagent_id, started_at, Some(&target_snapshot))
                .map_err(NativeError::from);
        }

        // Run the isolated read-only Reviewer subagent.
        let verification_report = Arc::new(Mutex::new(ReviewVerificationReport::default()));
        let step_emitter = Arc::clone(&emitter);
        let on_step: ads_reviewer::ReviewStepCallback = Arc::new(move |step| {
            step_emitter.upsert_step(step);
        });

        let reviewer_result = (self.reviewer)(ReviewerRequest {
            payload,
            repo_path: resolved.repo_path.clone(),
            profile_id,
            job_id: subagent_id.clone(),
            owner: entry.auth_user_id.clone(),
            cancellation: tool_ctx.cancellation.clone(),
            verification_report: Arc::clone(&verification_report),
            on_step: Some(on_step),
        })
        .await;

        if tool_ctx.cancellation.is_cancelled() {
            return self
                .finish_cancelled(&emitter, &subagent_id, started_at, Some(&target_snapshot))
                .map_err(NativeError::from);
        }

        let report = verification_report
            .lock()
            .expect("verification report lock")
            .clone();
        let verification_summary = format_verification_summary(&report);

        let mut verdict = match reviewer_result {
            Ok(verdict) => verdict,
            Err(ReviewError::Incomplete(message)) => {
                let (published, comment_err) = self
                    .publish_issue_verdict(
                        &emitter,
                        &subagent_id,
                        &resolved,
                        IssueVerdictStatus::Incomplete,
                        &message,
                        &[],
                        &report,
                    )
                    .await;
                return Ok(self.finish_operational(
                    &emitter,
                    &subagent_id,
                    started_at,
                    Some(&target_snapshot),
                    IssueVerdictStatus::Incomplete,
                    &message,
                    published,
                    comment_err,
                ));
            }
            Err(error) => {
                let message = error.to_string();
                let (published, comment_err) = self
                    .publish_issue_verdict(
                        &emitter,
                        &subagent_id,
                        &resolved,
                        IssueVerdictStatus::Error,
                        &message,
                        &[],
                        &report,
                    )
                    .await;
                return Ok(self.finish_operational(
                    &emitter,
                    &subagent_id,
                    started_at,
                    Some(&target_snapshot),
                    IssueVerdictStatus::Error,
                    &message,
                    published,
                    comment_err,
                ));
            }
        };

        // Enforce PASS invariants: verification command started & exited 0, and target did not drift.
        if verdict.status == ReviewVerdictStatus::Pass {
            if report.commands.is_empty() || !report.has_successful_command() {
                verdict = ReviewVerdict {
                    status: ReviewVerdictStatus::Incomplete,
                    summary: "Reviewer PASS requires at least one selected verification command to start and complete successfully.".to_string(),
                    defects: Vec::new(),
                    reviewer_profile_id: verdict.reviewer_profile_id,
                    reviewed_at: now_ms(),
                };
            } else if let Err(drift_err) = self.revalidate_target(&resolved, &expected_key).await {
                verdict = ReviewVerdict {
                    status: ReviewVerdictStatus::Incomplete,
                    summary: drift_err.to_string(),
                    defects: Vec::new(),
                    reviewer_profile_id: verdict.reviewer_profile_id,
                    reviewed_at: now_ms(),
                };
            }
        }

        let issue_status = match verdict.status {
            ReviewVerdictStatus::Pass => IssueVerdictStatus::Pass,
            ReviewVerdictStatus::Reject => IssueVerdictStatus::Reject,
            ReviewVerdictStatus::Incomplete => IssueVerdictStatus::Incomplete,
        };
        let (published, comment_err) = self
            .publish_issue_verdict(
                &emitter,
                &subagent_id,
                &resolved,
                issue_status,
                &verdict.summary,
                &verdict.defects,
                &report,
            )
            .await;

        let completed_at = now_ms();
        let elapsed_ms = (completed_at - started_at).max(0);
        let ui_status = match verdict.status {
            ReviewVerdictStatus::Pass => "pass",
            ReviewVerdictStatus::Reject => "reject",
            ReviewVerdictStatus::Incomplete => "incomplete",
        };
        emitter.update_and_emit(|snapshot| {
            snapshot.status = ui_status.to_string();
            snapshot.completed_at = Some(completed_at);
            snapshot.elapsed_ms = Some(elapsed_ms);
            snapshot.summary = Some(verdict.summary.clone());
            snapshot.defects = verdict.defects.clone();
            snapshot.issue_comment_published = published;
            snapshot.issue_comment_error = comment_err.clone();
        });

        let note = match verdict.status {
            ReviewVerdictStatus::Pass => {
                "Review PASSED for the current pinned commits. Summarize the result and ask the user for explicit delivery/merge authorization."
            }
            ReviewVerdictStatus::Reject => {
                "Review REJECTED. Fix the reported defects, verify locally, push the updated commits, and call review_action again."
            }
            ReviewVerdictStatus::Incomplete => {
                "Review INCOMPLETE. Restore the reported precondition or verification environment, then call review_action again."
            }
        };

        Ok(json!({
            "ok": true,
            "subagentId": subagent_id,
            "status": verdict.status.as_str(),
            "issueId": target_snapshot.issue_id,
            "issueTitle": target_snapshot.issue_title,
            "issueUrl": target_snapshot.issue_url,
            "prNumber": target_snapshot.pr_number,
            "prUrl": target_snapshot.pr_url,
            "branch": target_snapshot.branch,
            "baseSha": target_snapshot.base_sha,
            "headSha": target_snapshot.head_sha,
            "summary": verdict.summary,
            "defects": verdict.defects,
            "verificationSummary": verification_summary,
            "issueCommentPublished": published,
            "issueCommentError": comment_err,
            "note": note,
        }))
    }

    async fn revalidate_target(
        &self,
        resolved: &ResolvedReview,
        expected_key: &str,
    ) -> Result<(), ReviewError> {
        let current = (self.target_resolver)(ResolveReviewRequest {
            project_id: resolved.project_id.clone(),
            repo_path: resolved.repo_path.clone(),
            auth_user_id: resolved.auth_user_id.clone(),
            branch: Some(resolved.branch.clone()),
            pr_number: (resolved.pr_number > 0).then_some(resolved.pr_number),
        })
        .await
        .map_err(|_| {
            ReviewError::Incomplete(
                "Review target changed during execution; no authoritative PASS verdict is available."
                    .to_string(),
            )
        })?;
        if review_key(&current) != expected_key {
            return Err(ReviewError::Incomplete(
                "Review target HEAD or base commit drifted during review; no authoritative PASS verdict is available."
                    .to_string(),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_issue_verdict(
        &self,
        emitter: &SubagentEmitter,
        subagent_id: &str,
        resolved: &ResolvedReview,
        status: IssueVerdictStatus,
        summary: &str,
        defects: &[ReviewDefect],
        _verification_report: &ReviewVerificationReport,
    ) -> (Option<bool>, Option<String>) {
        let issue_id = resolved.target.issue.id.unwrap_or_default();
        if issue_id <= 0 {
            return (None, None);
        }
        let publish_step_id = format!("{subagent_id}:publish");
        let publish_started = now_ms();
        emitter.upsert_step(ReviewSubagentStep {
            id: publish_step_id.clone(),
            kind: "publish".to_string(),
            title: format!("Publish verdict to GitHub Issue #{issue_id}"),
            status: "running".to_string(),
            detail: Some(status.as_str().to_string()),
            output: None,
            exit_code: None,
            started_at: Some(publish_started),
            completed_at: None,
        });

        let body = build_issue_verdict_comment(&IssueVerdictCommentInput {
            status,
            job_id: subagent_id.to_string(),
            pr_number: u64::try_from(resolved.pr_number).ok().filter(|n| *n > 0),
            base_sha: resolved.target.base_commit.clone(),
            head_sha: resolved.target.head_commit.clone(),
            summary: summary.to_string(),
            defects: Some(defects.to_vec()),
            published_at: Some(now_ms()),
        });
        match (self.publisher)(IssueCommentRequest {
            repo_path: resolved.repo_path.clone(),
            issue_id,
            body,
        })
        .await
        {
            Ok(()) => {
                emitter.upsert_step(ReviewSubagentStep {
                    id: publish_step_id,
                    kind: "publish".to_string(),
                    title: format!("Publish verdict to GitHub Issue #{issue_id}"),
                    status: "completed".to_string(),
                    detail: Some(format!("Posted {} verdict comment", status.as_str())),
                    output: None,
                    exit_code: None,
                    started_at: Some(publish_started),
                    completed_at: Some(now_ms()),
                });
                (Some(true), None)
            }
            Err(error) => {
                emitter.upsert_step(ReviewSubagentStep {
                    id: publish_step_id,
                    kind: "publish".to_string(),
                    title: format!("Publish verdict to GitHub Issue #{issue_id}"),
                    status: "failed".to_string(),
                    detail: Some("Comment publish failed".to_string()),
                    output: Some(error.clone()),
                    exit_code: None,
                    started_at: Some(publish_started),
                    completed_at: Some(now_ms()),
                });
                (Some(false), Some(error))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_operational(
        &self,
        emitter: &SubagentEmitter,
        subagent_id: &str,
        started_at: i64,
        target: Option<&SubagentTargetSnapshot>,
        status: IssueVerdictStatus,
        message: &str,
        published: Option<bool>,
        comment_err: Option<String>,
    ) -> Value {
        let completed_at = now_ms();
        let elapsed_ms = (completed_at - started_at).max(0);
        let ui_status = match status {
            IssueVerdictStatus::Incomplete => "incomplete",
            _ => "failed",
        };
        emitter.update_and_emit(|snapshot| {
            snapshot.status = ui_status.to_string();
            snapshot.completed_at = Some(completed_at);
            snapshot.elapsed_ms = Some(elapsed_ms);
            snapshot.summary = Some(message.to_string());
            snapshot.issue_comment_published = published;
            snapshot.issue_comment_error = comment_err.clone();
        });
        json!({
            "ok": true,
            "subagentId": subagent_id,
            "status": status.as_str(),
            "issueId": target.and_then(|t| t.issue_id),
            "issueTitle": target.and_then(|t| t.issue_title.clone()),
            "issueUrl": target.and_then(|t| t.issue_url.clone()),
            "prNumber": target.and_then(|t| t.pr_number),
            "prUrl": target.and_then(|t| t.pr_url.clone()),
            "branch": target.and_then(|t| t.branch.clone()),
            "baseSha": target.and_then(|t| t.base_sha.clone()),
            "headSha": target.and_then(|t| t.head_sha.clone()),
            "summary": message,
            "defects": [],
            "issueCommentPublished": published,
            "issueCommentError": comment_err,
            "note": "Review did not reach a PASS/REJECT verdict. Restore the reported precondition and call review_action again.",
        })
    }

    fn finish_cancelled(
        &self,
        emitter: &SubagentEmitter,
        _subagent_id: &str,
        started_at: i64,
        _target: Option<&SubagentTargetSnapshot>,
    ) -> Result<Value, NativeError> {
        let completed_at = now_ms();
        let elapsed_ms = (completed_at - started_at).max(0);
        emitter.update_and_emit(|snapshot| {
            snapshot.status = "cancelled".to_string();
            snapshot.completed_at = Some(completed_at);
            snapshot.elapsed_ms = Some(elapsed_ms);
            snapshot.summary = Some("Reviewer subagent cancelled.".to_string());
            for step in &mut snapshot.steps {
                if step.status == "running" {
                    step.status = "failed".to_string();
                    step.completed_at = Some(completed_at);
                }
            }
        });
        Err(NativeError::Cancelled)
    }

    fn resolve_reviewer_metadata(&self) -> (Option<String>, Option<String>, Option<String>) {
        let Ok(connection) = self.db.connect() else {
            return (None, None, None);
        };
        let Ok(Some(profile)) = get_default_role_profile(&connection, ROLE_REVIEWER) else {
            return (None, None, None);
        };
        let agent_id = get_role_profile_agent(&connection, &profile.id)
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty());
        let model_id = (!profile.model_id.trim().is_empty()).then_some(profile.model_id.clone());
        (Some(profile.id), agent_id, model_id)
    }
}

/// Builds an `ActionToolsFactory` that executes `review_action` inline as a read-only
/// Reviewer subagent inside the active Acopilot turn (ADR 0080).
pub fn review_subagent_tools_factory(
    db: StateDb,
    options: ReviewerSubagentOptions,
) -> ActionToolsFactory {
    let runner = Arc::new(ReviewerSubagentRunner::new(db, options));
    Arc::new(move |entry: &LaneTurn, tool_ctx: ActionToolContext| {
        if !allows_subagent_review_for_turn(entry) {
            return None;
        }
        let runner = Arc::clone(&runner);
        let entry = entry.clone();
        Some(ActionTools::new_with_arguments(move |arguments| {
            let runner = Arc::clone(&runner);
            let entry = entry.clone();
            let tool_ctx = tool_ctx.clone();
            async move { runner.run_for_turn(&entry, tool_ctx, arguments).await }
        }))
    })
}

pub fn allows_subagent_review_for_turn(entry: &LaneTurn) -> bool {
    entry.lane_namespace == WEB_ACOPILOT_NAMESPACE && entry.kind == LaneTurnKind::UserPrompt
}

fn format_verification_summary(report: &ReviewVerificationReport) -> Option<String> {
    if report.commands.is_empty() {
        return None;
    }
    let summary = report
        .commands
        .iter()
        .map(|cmd| {
            format!(
                "{} (exit {}, started={})",
                cmd.command, cmd.exit_code, cmd.started
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(summary)
}

fn short_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(12).map(|(i, _)| i).unwrap_or(sha.len());
    &sha[..end]
}

async fn resolve_repo_root(workspace_root: &Path) -> PathBuf {
    git_stdout(workspace_root, &["rev-parse", "--show-toplevel"])
        .await
        .map(PathBuf::from)
        .or_else(|| std::fs::canonicalize(workspace_root).ok())
        .unwrap_or_else(|| workspace_root.to_path_buf())
}

async fn current_branch(repo_path: &Path) -> Option<String> {
    git_stdout(repo_path, &["branch", "--show-current"])
        .await
        .filter(|branch| !branch.is_empty())
}

async fn git_stdout(repo_path: &Path, args: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        GIT_TIMEOUT,
        Command::new("git")
            .args(args)
            .current_dir(repo_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ads_reviewer::{ReviewIssue, ReviewTarget, ReviewTestReport};
    use ads_runtime::LaneTurnKey;
    use serde_json::Map;
    use std::process::Command as StdCommand;
    use tempfile::tempdir;

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let output = StdCommand::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn sample_turn(repo: &Path) -> LaneTurn {
        LaneTurn {
            key: LaneTurnKey::PromptQueue(1),
            kind: LaneTurnKind::UserPrompt,
            client_message_id: "turn-1".to_string(),
            auth_user_id: "user-1".to_string(),
            user_id: 1,
            session_id: "project-1".to_string(),
            chat_session_id: "acopilot".to_string(),
            history_key: "user-1::project-1::acopilot".to_string(),
            logical_history_key: "user-1::project-1::acopilot".to_string(),
            lane_namespace: WEB_ACOPILOT_NAMESPACE.to_string(),
            lane_generation: 1,
            workspace_root: repo.to_string_lossy().to_string(),
            payload: Map::new(),
            history_display_text: None,
            created_at: 1,
            started_at: Some(1),
        }
    }

    #[tokio::test]
    async fn inline_reviewer_subagent_streams_steps_publishes_comment_and_returns_pass() {
        let dir = tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["config", "user.email", "dev@example.com"]);
        run_git(&repo, &["config", "user.name", "Dev"]);
        std::fs::write(repo.join("main.rs"), "fn main() {}\n").expect("write");
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["checkout", "-q", "-b", "feat/787-single-lane"]);
        std::fs::write(repo.join("main.rs"), "fn main() { println!(\"hi\"); }\n").expect("write");
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-q", "-m", "feat"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        let db = StateDb::open(dir.path().join("state.db")).expect("state db");
        let resolved_repo = repo.clone();
        let resolved_base = base_sha.clone();
        let resolved_head = head_sha.clone();
        let resolver: TargetResolver = Arc::new(move |req| {
            let repo = resolved_repo.clone();
            let base = resolved_base.clone();
            let head = resolved_head.clone();
            Box::pin(async move {
                Ok(ResolvedReview {
                    project_id: req.project_id,
                    repo_path: repo,
                    auth_user_id: req.auth_user_id,
                    branch: "feat/787-single-lane".to_string(),
                    pr_number: 788,
                    pr_url: "https://github.com/org/repo/pull/788".to_string(),
                    target: ReviewTarget {
                        issue: ReviewIssue {
                            id: Some(787),
                            title: "Single-lane subagent reviewer".to_string(),
                            description: Some("Migrate to inline subagent".to_string()),
                            acceptance_criteria: Some(vec!["Streams subagent card".to_string()]),
                        },
                        base_ref: "dev".to_string(),
                        head_ref: "feat/787-single-lane".to_string(),
                        base_commit: Some(base),
                        head_commit: Some(head),
                        adrs: Some(Vec::new()),
                    },
                })
            })
        });

        let reviewer: ReviewerRunner = Arc::new(move |req| {
            Box::pin(async move {
                if let Some(on_step) = req.on_step.as_ref() {
                    on_step(ReviewSubagentStep {
                        id: "step-verify".to_string(),
                        kind: "verification".to_string(),
                        title: "Verify: cargo test".to_string(),
                        status: "completed".to_string(),
                        detail: None,
                        output: Some("test result: ok".to_string()),
                        exit_code: Some(0),
                        started_at: Some(10),
                        completed_at: Some(20),
                    });
                }
                req.verification_report
                    .lock()
                    .expect("report")
                    .commands
                    .push(ReviewTestReport {
                        command: "cargo test".to_string(),
                        exit_code: 0,
                        summary: "ok".to_string(),
                        output: Some("test result: ok".to_string()),
                        started: true,
                    });
                Ok(ReviewVerdict {
                    status: ReviewVerdictStatus::Pass,
                    summary: "All checks passed.".to_string(),
                    defects: Vec::new(),
                    reviewer_profile_id: req.profile_id,
                    reviewed_at: now_ms(),
                })
            })
        });

        let published_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let published_ref = Arc::clone(&published_bodies);
        let publisher: IssueCommentPublisher = Arc::new(move |req| {
            let published_ref = Arc::clone(&published_ref);
            Box::pin(async move {
                published_ref.lock().expect("published").push(req.body);
                Ok(())
            })
        });

        let factory = review_subagent_tools_factory(
            db,
            ReviewerSubagentOptions {
                target_resolver: Some(resolver),
                reviewer: Some(reviewer),
                publisher: Some(publisher),
            },
        );

        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let emitted_ref = Arc::clone(&emitted);
        let prompt_ctx = PromptRunContext::new(Arc::new(move |event| {
            emitted_ref.lock().expect("emitted").push(event);
        }));
        let turn = sample_turn(&repo);
        let tools = factory(
            &turn,
            ActionToolContext {
                prompt_context: prompt_ctx,
                cancellation: ads_native::Cancellation::new(),
            },
        )
        .expect("subagent tools");

        let result = tools
            .review_action_with_arguments(json!({}))
            .await
            .expect("review result");

        assert_eq!(result["ok"], true);
        assert_eq!(result["status"], "PASS");
        assert_eq!(result["prNumber"], 788);
        assert_eq!(result["issueId"], 787);
        assert_eq!(result["issueCommentPublished"], true);
        assert_eq!(published_bodies.lock().expect("published").len(), 1);

        let events = emitted.lock().expect("emitted");
        assert!(events.len() >= 4);
        let last = events.last().expect("final event");
        assert_eq!(last["type"], "subagent");
        assert_eq!(last["subagent"]["status"], "pass");
        assert_eq!(last["subagent"]["summary"], "All checks passed.");
        assert!(
            last["subagent"]["steps"]
                .as_array()
                .expect("steps")
                .iter()
                .any(|s| s["id"] == "step-verify" && s["status"] == "completed")
        );
    }
}
