use crate::agent::AgentBackend;
use crate::agent_registry;
use crate::agent_runner::{
    is_stuck_or_timeout_error, EXIT_ALREADY_RUNNING, EXIT_CODE_SIGNAL_TERMINATED,
    EXIT_QUOTA_EXHAUSTED,
};
use crate::commands::fix::{
    agent_exit_code, create_pr_phase, effective_start_phase, fetch_issue_details, monitor_pr_phase,
    run_agent_phase, update_orchestration_phase, AgentPhasePrompts, IssueContext, WorktreeContext,
};
use crate::minion_lock::MinionLock;
use crate::minion_registry::{
    is_session_established, mark_minion_failed, revert_to_stopped, with_registry, MinionMode,
    OrchestrationPhase,
};
use crate::minion_resolver;
use crate::session_claim::{self, SessionClaimError};
use crate::tmux::TmuxGuard;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use tokio::time::Duration;
use uuid::Uuid;

/// PR monitoring budget for a resumed Minion. `gru resume` has no
/// `--monitor-timeout` / `--review-timeout` flags and the original values
/// aren't persisted, so every resume (`do` and `adopt` alike) uses the same
/// defaults as a fresh `gru do`: 24 hours of monitoring, no review timeout.
const RESUME_MONITOR_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

/// Context produced by `check_resumption_preconditions`, consumed by `run_resume_pipeline`.
struct ResumeContext {
    wt_ctx: WorktreeContext,
    issue_ctx: IssueContext,
    backend: Box<dyn AgentBackend>,
    resume_prompt: Option<String>,
    start_phase: OrchestrationPhase,
    effective_timeout: Option<String>,
    no_watch: bool,
    /// The command that originally created this minion (e.g., "do", "prompt", "review").
    command: String,
    /// The registry's stored prompt; fallback for rebuilding a `prompt`
    /// minion's original prompt on a fresh-start retry.
    stored_prompt: String,
    /// Whether the registry already records a PR for this minion; blocks
    /// rewinding a `Failed` phase (see `effective_start_phase`).
    has_pr: bool,
    /// Advisory lock held for the lifetime of the resume pipeline. Prevents
    /// concurrent `gru resume` / `gru attach` from spawning a second agent
    /// against the same minion (issue #865). Released on drop.
    _minion_lock: MinionLock,
}

/// Handles the resume command: resumes a stopped Minion in autonomous mode.
///
/// Unlike `gru attach` (which runs interactively), `gru resume` runs in
/// autonomous mode with stream-json monitoring and auto-PR creation — the
/// same execution model as `gru do`.
///
/// Flow:
/// 1. Resolve the minion ID and load registry info
/// 2. Check that the minion is stopped (error if already running)
/// 3. Spawn Claude with `--resume` in stream-json mode
/// 4. Monitor output with progress display and timeout detection
/// 5. Auto-create PR if branch was pushed
/// 6. Update registry on exit
pub(crate) async fn handle_resume(
    id: String,
    additional_prompt: Option<String>,
    timeout_opt: Option<String>,
    quiet: bool,
) -> Result<i32> {
    let ctx = match check_resumption_preconditions(id, additional_prompt, timeout_opt).await {
        Ok(ctx) => ctx,
        Err(e) if e.downcast_ref::<SessionClaimError>().is_some() => {
            // `gru do` returns EXIT_ALREADY_RUNNING on the same condition so
            // lab can short-circuit retries; keep resume's contract aligned.
            eprintln!("{:#}", e);
            return Ok(EXIT_ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };
    run_resume_pipeline(ctx, quiet).await
}

/// Validates resumption preconditions: resolves the minion, claims the session,
/// checks attempt count and timeout, builds the prompt, and resolves the backend.
///
/// Returns a `ResumeContext` ready for `run_resume_pipeline`.
async fn check_resumption_preconditions(
    id: String,
    additional_prompt: Option<String>,
    timeout_opt: Option<String>,
) -> Result<ResumeContext> {
    // Resolve the minion ID (same smart resolution as gru path/attach)
    let minion = minion_resolver::resolve_minion(&id).await?;

    // Acquire the per-minion advisory lock before touching the registry
    // or checking the worktree (so `gru clean` cannot remove it underneath
    // us, issue #1031). If another process already owns this minion we bail
    // out without mutating any shared state. Held for the lifetime of the
    // resume pipeline; released on drop (issue #865).
    //
    // On contention the error is `SessionClaimError::LockContention`;
    // `handle_resume` downcasts any `SessionClaimError` variant (lock or
    // registry) to exit with `EXIT_ALREADY_RUNNING`, keeping the retry
    // contract uniform across both barriers.
    let minion_lock = MinionLock::try_acquire(&minion.minion_id)?;

    // Verify minion directory still exists
    if !minion.worktree_path.exists() {
        bail!(
            "Minion directory no longer exists: {}\n\
             The worktree may have been removed. Try 'gru status' to see active minions.",
            minion.worktree_path.display()
        );
    }

    // Validate the checkout under the lock, before claiming the session, so a
    // `gru clean` that removed it (but kept the metadata dir) can't leave us
    // running from the wrong directory.
    let lock_id = minion.minion_id.clone();
    if let Some(entry) = with_registry(move |reg| Ok(reg.get(&lock_id).cloned())).await? {
        let ws = crate::workspace::Workspace::global().context("Failed to initialize workspace")?;
        if let Some(reason) = entry.missing_checkout_reason(ws.work()) {
            // Retire the invalid entry so Lab/quota logic stops retrying it;
            // terminal records are left alone (checked at write time).
            if let Err(e) = crate::minion_registry::retire_unusable_minion(&minion.minion_id).await
            {
                log::warn!("Failed to retire Minion {}: {:#}", minion.minion_id, e);
            }
            bail!(
                "Cannot resume Minion {}: {}. It was probably removed by `gru clean`; \
                 use `gru do <issue> --force-new` to start fresh.",
                minion.minion_id,
                reason
            );
        }
    }

    // Atomically check registry state and claim as Autonomous with our own
    // PID in a single file-locked write. Passing `claim_pid` here closes the
    // TOCTOU window where a concurrent claimer would otherwise observe
    // `mode=Autonomous, pid=None` and reset + claim the minion, producing two
    // live resumes against the same session (issues #862 and #864).
    let parent_pid = std::process::id();
    let parent_start_time = crate::minion_registry::get_process_start_time(parent_pid);
    let registry_info = session_claim::check_and_claim_session(
        &minion.minion_id,
        MinionMode::Autonomous,
        Some((parent_pid, parent_start_time)),
        false, // not graceful: resume requires registry
    )
    .await?;

    let info = match registry_info {
        Some(info) => info,
        None => {
            bail!(
                "Minion {} is not in the registry. Cannot resume without session context.\n\
                 Use 'gru attach {}' for interactive mode instead.",
                minion.minion_id,
                minion.minion_id
            );
        }
    };

    // Parse owner/repo from "owner/repo" format
    let (owner, repo_name) = info
        .repo
        .split_once('/')
        .map(|(o, r)| (o.to_string(), r.to_string()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid repo format in registry: '{}' (expected 'owner/repo')",
                info.repo
            )
        })?;

    let session_id = info.session_id;
    let issue_num = info.issue;
    let branch_name = info.branch;
    let agent_name = info.agent_name;
    let agent_profile = info.agent_profile;
    let command = info.command;
    let stored_prompt = info.prompt;
    let has_pr = info.pr.is_some();
    let session_established = info.session_established;
    let timeout_deadline: Option<DateTime<Utc>> = info.timeout_deadline;
    let no_watch = info.no_watch;
    let start_phase = info.orchestration_phase.clone();
    let wake_reason = info.wake_reason.clone();

    // Check if timeout_deadline has passed — fail instead of resuming
    if let Some(deadline) = timeout_deadline {
        if Utc::now() >= deadline {
            mark_minion_failed(&minion.minion_id).await;
            bail!(
                "Minion {} has passed its timeout deadline ({}). Marking as failed.",
                minion.minion_id,
                deadline
            );
        }
    }

    // Increment attempt_count for observability (given back if the run stops
    // on a usage quota, see `record_quota_exit`).  We do NOT enforce
    // max_resume_attempts here — that limit is enforced by `gru lab`'s
    // `should_resume_candidate()` for daemon-driven retries.  User-initiated
    // paths (`gru resume`, `gru attach` auto-resume) should not be blocked
    // by max_resume_attempts since the human made an explicit decision.
    let mid = minion.minion_id.clone();
    if let Err(e) = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.record_resume_attempt();
        })
    })
    .await
    {
        log::warn!(
            "Failed to increment attempt_count for {}: {:#}",
            minion.minion_id,
            e
        );
    }

    let session_uuid = match Uuid::parse_str(&session_id) {
        Ok(uuid) => uuid,
        Err(e) => {
            // Revert registry to Stopped since we claimed Autonomous but can't proceed
            revert_to_stopped(&minion.minion_id).await;
            return Err(anyhow::anyhow!(e).context("Failed to parse session ID from registry"));
        }
    };

    // Clear wake_reason unconditionally so it never leaks in the registry,
    // regardless of which prompt branch wins below.
    if wake_reason.is_some() {
        let mid = minion.minion_id.clone();
        if let Err(e) = with_registry(move |reg| {
            reg.update(&mid, |i| {
                i.wake_reason = None;
            })
        })
        .await
        {
            log::warn!(
                "Failed to clear wake_reason for {}: {}",
                minion.minion_id,
                e
            );
        }
    }

    // Build the continuation prompt.
    // Priority: explicit additional_prompt > wake_reason (review-focused) > None (use default).
    //
    // Note: when the lab daemon wakes a minion for new reviews it sets start_phase =
    // MonitoringPr, so the agent-run phase is skipped and the prompt is never passed
    // to the agent directly. In that case `wake_reason` acts as metadata signalling
    // WHY the minion was woken, and the actual review response is handled by
    // `monitor_pr_lifecycle`'s own review-detection loop.
    let resume_prompt = if let Some(ref extra) = additional_prompt {
        Some(format!(
            "Continue working on this issue. Additional instructions: {}",
            extra
        ))
    } else {
        wake_reason
    };

    // Resolve the agent backend from the registry's recorded backend/profile
    // (never `--agent` or the current config default).
    let backend =
        match agent_registry::resolve_recorded_agent(&agent_name, agent_profile.as_deref()) {
            Ok(r) => r.backend,
            Err(e) => {
                // Revert registry to Stopped since we claimed Autonomous but can't proceed
                revert_to_stopped(&minion.minion_id).await;
                return Err(e.context("Failed to resolve agent backend for resume"));
            }
        };

    // Review minions only keep a truncated prompt preview, so a review whose
    // session never got established can't be retried from scratch here.
    if let Err(e) =
        check_review_resumable(&command, &*backend, session_established, &minion.minion_id)
    {
        revert_to_stopped(&minion.minion_id).await;
        return Err(e);
    }

    // Compute effective timeout: use CLI flag if provided, otherwise compute
    // remaining time from timeout_deadline. This ensures resumed minions honor
    // the original timeout budget rather than resetting it.
    let effective_timeout: Option<String> = if timeout_opt.is_some() {
        timeout_opt
    } else if let Some(deadline) = timeout_deadline {
        let remaining = deadline - Utc::now();
        if remaining.num_seconds() > 0 {
            Some(format!("{}s", remaining.num_seconds()))
        } else {
            // Deadline just passed between the check above and here — treat as expired
            mark_minion_failed(&minion.minion_id).await;
            bail!(
                "Minion {} has passed its timeout deadline ({}). Marking as failed.",
                minion.minion_id,
                deadline
            );
        }
    } else {
        None
    };

    // Resolve host from worktree git remote, falling back to config-based inference
    let checkout_path = minion.checkout_path();
    let host = resolve_host_from_worktree(&checkout_path, &owner).await;

    let wt_ctx = WorktreeContext {
        minion_id: minion.minion_id.clone(),
        branch_name,
        minion_dir: minion.worktree_path.clone(),
        checkout_path,
        session_id: session_uuid,
        session_established,
    };

    let details = match issue_num {
        Some(num) => fetch_issue_details(&owner, &repo_name, &host, num).await,
        None => None,
    };
    let issue_ctx = IssueContext {
        owner,
        repo: repo_name,
        host,
        issue_num,
        details,
    };

    Ok(ResumeContext {
        wt_ctx,
        issue_ctx,
        backend,
        resume_prompt,
        start_phase,
        effective_timeout,
        no_watch,
        command,
        stored_prompt,
        has_pr,
        _minion_lock: minion_lock,
    })
}

/// Rejects resuming a `review` minion whose agent session was never
/// established. Other commands can restart from their original prompt; a
/// review can't, because only a 200-char preview of its prompt is stored.
fn check_review_resumable(
    command: &str,
    backend: &dyn AgentBackend,
    session_established: Option<bool>,
    minion_id: &str,
) -> Result<()> {
    if command == "review" && !is_session_established(backend, session_established) {
        bail!(
            "Review Minion {} never established a {} session, so there is nothing to resume.\n\
             Re-run `gru review` on the PR instead.",
            minion_id,
            backend.name()
        );
    }
    Ok(())
}

/// Runs the resume pipeline: agent session, PR creation, and PR monitoring.
///
/// Reuses the phase helpers from `fix/worker.rs` to avoid duplicating
/// orchestration logic.
async fn run_resume_pipeline(ctx: ResumeContext, quiet: bool) -> Result<i32> {
    let ResumeContext {
        mut wt_ctx,
        issue_ctx,
        backend,
        resume_prompt,
        start_phase,
        effective_timeout,
        no_watch,
        command,
        stored_prompt,
        has_pr,
        _minion_lock,
    } = ctx;

    // Rewind to Setup if a prior run crashed before the backend reported its
    // session ID; every phase check below uses the normalized phase.
    let start_phase =
        effective_start_phase(&*backend, &start_phase, wt_ctx.session_established, has_pr);

    // Adopted PRs have their own pipeline: no implementation, no PR creation,
    // and no failure-path branch rescue (which force-pushes).
    if command == crate::commands::fix::ADOPT_COMMAND {
        let _tmux_guard = TmuxGuard::new(&format!("gru:{}", wt_ctx.minion_id));
        println!(
            "🔄 Resuming adopted Minion {} in autonomous mode...",
            wt_ctx.minion_id
        );
        if resume_prompt.is_some() {
            println!("   (extra instructions are ignored for adopted PRs)");
        }
        return crate::commands::fix::run_adopted_pipeline(
            &*backend,
            &issue_ctx,
            &mut wt_ctx,
            &start_phase,
            quiet,
            effective_timeout.as_deref(),
            None, // review_timeout: same default as the `do` resume path
            RESUME_MONITOR_TIMEOUT,
        )
        .await;
    }

    // Non-"do" minions (e.g., "prompt", "review") only run the agent phase —
    // they should not create PRs or enter the monitoring lifecycle.
    let agent_only = !crate::minion_registry::is_pr_monitoring_command(&command);

    // Rename tmux window for the resume session
    let _tmux_guard = TmuxGuard::new(&format!("gru:{}", wt_ctx.minion_id));

    println!(
        "🔄 Resuming Minion {} in autonomous mode...",
        wt_ctx.minion_id
    );
    println!("📂 Workspace: {}", wt_ctx.checkout_path.display());

    // Phase: Run agent
    let agent_result = match run_agent_phase(
        &*backend,
        &issue_ctx,
        &mut wt_ctx,
        &start_phase,
        quiet,
        effective_timeout.as_deref(),
        AgentPhasePrompts {
            command: &command,
            resume_prompt: resume_prompt.as_deref(),
            stored_prompt: Some(&stored_prompt),
        },
    )
    .await
    {
        Ok(result) => result,
        Err(e) if is_stuck_or_timeout_error(&e) => {
            log::error!("🚨 {:#}", e);
            if agent_only {
                cleanup_registry(&wt_ctx.minion_id).await;
            }
            return Ok(1);
        }
        Err(e) => return Err(e),
    };

    // Check agent result — non-zero exit means failure
    if let Some(ref result) = agent_result {
        if result.quota.is_some() {
            // run_agent_phase recorded the pause and kept the phase resumable.
            cleanup_registry(&wt_ctx.minion_id).await;
            return Ok(EXIT_QUOTA_EXHAUSTED);
        }
        if !result.status.success() {
            println!("❌ Agent session exited with non-zero status");
            if agent_only {
                cleanup_registry(&wt_ctx.minion_id).await;
            }
            return Ok(crate::agent_runner::non_reserved_exit_code(
                result.status.code().unwrap_or(EXIT_CODE_SIGNAL_TERMINATED),
            ));
        }
    }

    // Agent-only commands (review, prompt) have no post-agent phases.
    // If the agent already ran in a prior invocation (start_phase past RunningAgent)
    // or just completed, mark as done and exit.  For previously-failed minions,
    // preserve the Failed phase and return a non-zero exit code so the failure
    // signal isn't lost.
    if agent_only && (agent_result.is_some() || start_phase > OrchestrationPhase::RunningAgent) {
        if start_phase == OrchestrationPhase::Failed {
            cleanup_registry(&wt_ctx.minion_id).await;
            println!(
                "❌ Minion {} was previously failed — cleaning up",
                wt_ctx.minion_id
            );
            return Ok(1);
        }
        update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Completed).await;
        cleanup_registry(&wt_ctx.minion_id).await;
        println!("✅ Resume completed for Minion {}", wt_ctx.minion_id);
        return Ok(agent_exit_code(&agent_result));
    }

    // Phase: Create PR
    let mut pr_number = create_pr_phase(&issue_ctx, &wt_ctx, &start_phase, false).await?;

    // Last resort: discover PR by head branch (handles manual PR creation or missing registry state)
    if pr_number.is_none() {
        pr_number = discover_pr_by_branch(&issue_ctx, &wt_ctx).await;
    }

    // Respect no_watch: skip lifecycle monitoring for fire-and-forget minions
    if no_watch {
        if let Some(ref pr_num) = pr_number {
            println!(
                "PR #{}. Skipping lifecycle monitoring (--no-watch).",
                pr_num
            );
        }
        update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Completed).await;
        cleanup_registry(&wt_ctx.minion_id).await;
        println!("✅ Resume completed for Minion {}", wt_ctx.minion_id);
        return Ok(agent_exit_code(&agent_result));
    }

    // Phase: Monitor PR lifecycle (reviews, CI, merge).
    // When no PR exists, monitor_pr_phase falls back to standalone CI monitoring —
    // aligning resume behavior with `gru do`.
    let monitor_timeout = RESUME_MONITOR_TIMEOUT;
    let monitor_result = monitor_pr_phase(
        &*backend,
        &issue_ctx,
        &wt_ctx,
        &pr_number,
        effective_timeout.as_deref(),
        None, // review_timeout: use default
        monitor_timeout,
    )
    .await;

    if monitor_result.is_err() {
        cleanup_registry(&wt_ctx.minion_id).await;
        return Ok(1);
    }

    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Completed).await;
    cleanup_registry(&wt_ctx.minion_id).await;
    println!("✅ Resume completed for Minion {}", wt_ctx.minion_id);
    Ok(agent_exit_code(&agent_result))
}

/// Best-effort registry cleanup: clear PID and set mode to Stopped.
///
/// Mirrors the cleanup in `fix::run_worker` so the minion isn't left in
/// Autonomous mode after the pipeline finishes.
async fn cleanup_registry(minion_id: &str) {
    let mid = minion_id.to_string();
    let _ = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.clear_pid();
            info.mode = MinionMode::Stopped;
        })
    })
    .await;
}

/// Last-resort PR discovery by head branch name.
///
/// Handles cases where the PR was created manually or the registry state is missing.
async fn discover_pr_by_branch(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
) -> Option<String> {
    match crate::ci::get_pr_number(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        &wt_ctx.branch_name,
        None,
    )
    .await
    {
        Ok(Some(num)) => {
            log::info!("Discovered PR #{} by branch name", num);
            Some(num.to_string())
        }
        Ok(None) => None,
        Err(e) => {
            log::warn!("Failed to discover PR by branch: {:#}", e);
            None
        }
    }
}

/// Resolve the GitHub host for a worktree by inspecting its git remote.
/// Falls back to extracting the host directly from the remote URL, then to
/// config-based `infer_github_host` if neither approach succeeds.
pub(crate) async fn resolve_host_from_worktree(
    checkout_path: &std::path::Path,
    owner: &str,
) -> String {
    let host_registry = crate::config::load_host_registry();

    // Try to get the host from the worktree's git remote
    let output = tokio::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(checkout_path)
        .output()
        .await;

    if let Ok(output) = output {
        if output.status.success() {
            let remote_url = String::from_utf8_lossy(&output.stdout).trim().to_string();
            // First try the full parser (validates against known hosts)
            if let Ok((host, _, _)) = crate::git::parse_github_remote(&remote_url, &host_registry) {
                crate::github::record_gh_endpoint_from_remote(&remote_url, &host_registry);
                return host;
            }
            // If the remote URL is valid but the host isn't in the registry,
            // extract the host directly so we don't wrongly default to github.com.
            if let Some(host) = extract_host_from_remote_url(&remote_url) {
                return host;
            }
        }
    }

    // Fallback to config-based heuristic
    crate::github::infer_github_host(owner, None)
}

/// Extract the hostname from a git remote URL without requiring it to be in the
/// known hosts registry. Supports HTTPS (`https://host/...`) and SSH (`git@host:...`).
fn extract_host_from_remote_url(url: &str) -> Option<String> {
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        // https://host/owner/repo.git -> host
        rest.split('/')
            .next()
            .map(|h| h.to_string())
            .filter(|h| !h.is_empty())
    } else if let Some(rest) = url.strip_prefix("git@") {
        // git@host:owner/repo.git -> host
        rest.split(':')
            .next()
            .map(|h| h.to_string())
            .filter(|h| !h.is_empty())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_handle_resume_with_invalid_id() {
        let result = handle_resume("nonexistent-minion-xyz".to_string(), None, None, false).await;
        assert!(result.is_err());

        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
        assert!(err_msg.contains("gru status"));
    }

    #[tokio::test]
    async fn test_handle_resume_with_prompt_and_invalid_id() {
        let result = handle_resume(
            "nonexistent-minion-xyz".to_string(),
            Some("Add error handling".to_string()),
            None,
            false,
        )
        .await;
        assert!(result.is_err());

        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(err_msg.contains("Could not resolve ID"));
    }

    #[test]
    fn test_extract_host_from_remote_url_https() {
        assert_eq!(
            extract_host_from_remote_url("https://github.example.com/owner/repo.git"),
            Some("github.example.com".to_string())
        );
        assert_eq!(
            extract_host_from_remote_url("https://github.com/owner/repo.git"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn test_extract_host_from_remote_url_ssh() {
        assert_eq!(
            extract_host_from_remote_url("git@github.example.com:owner/repo.git"),
            Some("github.example.com".to_string())
        );
        assert_eq!(
            extract_host_from_remote_url("git@github.com:owner/repo.git"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn test_extract_host_from_remote_url_invalid() {
        assert_eq!(extract_host_from_remote_url("not-a-url"), None);
        assert_eq!(extract_host_from_remote_url(""), None);
    }

    #[test]
    fn test_is_pr_monitoring_command_do() {
        assert!(crate::minion_registry::is_pr_monitoring_command("do"));
    }

    #[test]
    fn test_is_pr_monitoring_command_legacy_fix() {
        assert!(crate::minion_registry::is_pr_monitoring_command("fix"));
    }

    #[test]
    fn test_is_pr_monitoring_command_adopt() {
        assert!(crate::minion_registry::is_pr_monitoring_command("adopt"));
    }

    #[test]
    fn test_is_pr_monitoring_command_review() {
        assert!(!crate::minion_registry::is_pr_monitoring_command("review"));
    }

    #[test]
    fn test_is_pr_monitoring_command_prompt() {
        assert!(!crate::minion_registry::is_pr_monitoring_command("prompt"));
    }

    #[test]
    fn test_check_review_resumable_rejects_unestablished_review() {
        use crate::agent::test_support::ScriptBackend;
        let assigning = ScriptBackend::new("", true);

        for established in [None, Some(false)] {
            let err = check_review_resumable("review", &assigning, established, "M001")
                .unwrap_err()
                .to_string();
            assert!(err.contains("gru review"), "{err}");
        }
        assert!(check_review_resumable("review", &assigning, Some(true), "M001").is_ok());
    }

    #[test]
    fn test_check_review_resumable_allows_other_commands_and_legacy_entries() {
        use crate::agent::test_support::ScriptBackend;
        let assigning = ScriptBackend::new("", true);
        let preassigned = ScriptBackend::new("", false);

        // `do` / `prompt` can restart from their original prompt.
        assert!(check_review_resumable("prompt", &assigning, Some(false), "M001").is_ok());
        assert!(check_review_resumable("do", &assigning, None, "M001").is_ok());
        // Legacy Claude review entries stay resumable.
        assert!(check_review_resumable("review", &preassigned, None, "M001").is_ok());
    }
}
