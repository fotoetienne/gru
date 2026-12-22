use crate::agent::AgentBackend;
use crate::agent_registry;
use crate::agent_runner::{
    is_stuck_or_timeout_error, parse_timeout, EXIT_ALREADY_RUNNING, EXIT_CODE_SIGNAL_TERMINATED,
    EXIT_QUOTA_EXHAUSTED,
};
use crate::commands::fix::{
    agent_exit_code, continuation_prompt, create_pr_phase, effective_start_phase,
    fetch_issue_details, monitor_pr_phase, run_agent_phase, stopped_before_push,
    update_orchestration_phase, AgentPhasePrompts, IssueContext, WorktreeContext,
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
    /// Phase to continue from, already mapped by `effective_start_phase`.
    start_phase: OrchestrationPhase,
    /// See `AgentPhasePrompts::unpushed`.
    unpushed: bool,
    effective_timeout: Option<String>,
    no_watch: bool,
    /// The command that originally created this minion (e.g., "do", "prompt", "review").
    command: String,
    /// The registry's stored prompt; fallback for rebuilding a `prompt`
    /// minion's original prompt on a fresh-start retry.
    stored_prompt: String,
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
    // Reject a bad `--timeout` before claiming or changing anything.
    let extended_deadline = timeout_opt
        .as_deref()
        .map(deadline_after)
        .transpose()
        .context("Invalid --timeout value")?;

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

    // Whether the agent runs although its phase is over, to push its commits.
    // Decided once, so a prompt accepted because of it always reaches the agent.
    let mut unpushed = false;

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

        // A backend that can't be resolved is reported after the claim.
        if let Ok(agent) = agent_registry::resolve_recorded_agent(
            &entry.agent_name,
            entry.agent_profile.as_deref(),
        ) {
            let start_phase = effective_start_phase(
                &*agent.backend,
                &entry.orchestration_phase,
                entry.failed_phase.as_ref(),
                entry.session_established,
                entry.pr.is_some(),
            );
            if start_phase == OrchestrationPhase::CreatingPr {
                let owner = entry.repo.split('/').next().unwrap_or_default();
                let host = resolve_host_from_worktree(&entry.checkout_path(), owner).await;
                unpushed = stopped_before_push(&*agent.backend, &start_phase, &entry, &host).await;
            }
            // Refuse a prompt the agent would never see here, since the claim
            // below already changes the entry (e.g. it un-archives it).
            if additional_prompt.is_some() && !unpushed {
                check_prompt_reaches_agent(&entry.command, &start_phase, &minion.minion_id)?;
            }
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

    let waiting = info.waits_for_answer();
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
    let recorded_phase = info.orchestration_phase;
    let failed_phase = info.failed_phase;
    let wake_reason = info.wake_reason.clone();

    // Check if timeout_deadline has passed — fail instead of resuming, unless
    // the user granted more time with an explicit `--timeout`.
    if let Some(deadline) = timeout_deadline.filter(|_| timeout_opt.is_none()) {
        if Utc::now() >= deadline {
            return Err(expire(&minion.minion_id, deadline, waiting).await);
        }
    }

    // Resolve the agent backend from the registry's recorded backend/profile
    // (never `--agent` or the current config default). An error is reported
    // below, after the attempt is counted, so Lab's retries stay bounded.
    let backend = agent_registry::resolve_recorded_agent(&agent_name, agent_profile.as_deref())
        .map(|r| {
            let start_phase = effective_start_phase(
                &*r.backend,
                &recorded_phase,
                failed_phase.as_ref(),
                session_established,
                has_pr,
            );
            (r.backend, start_phase)
        });

    // Check again in case Lab finished the Minion since the check above.
    unpushed &= matches!(&backend, Ok((_, OrchestrationPhase::CreatingPr)));
    if let (Some(_), Ok((_, start_phase))) = (&additional_prompt, &backend) {
        if !unpushed {
            if let Err(e) = check_prompt_reaches_agent(&command, start_phase, &minion.minion_id) {
                revert_to_stopped(&minion.minion_id).await;
                return Err(e);
            }
        }
    }

    // Increment attempt_count for observability (given back if the run stops
    // on a usage quota, see `record_quota_exit`).  We do NOT enforce
    // max_resume_attempts here — that limit is enforced by `gru lab`'s
    // `should_resume_candidate()` for daemon-driven retries.  User-initiated
    // paths (`gru resume`, `gru attach` auto-resume) should not be blocked
    // by max_resume_attempts since the human made an explicit decision.
    //
    // The same write stores the extra time from `--timeout`, so later resumes
    // (by hand, or by Lab after a quota pause or crash) don't see the old
    // deadline and fail the Minion.
    let mid = minion.minion_id.clone();
    if let Err(e) = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.record_resume_attempt();
            info.timeout_deadline = extend_deadline(info.timeout_deadline, extended_deadline);
            if extended_deadline.is_some() {
                info.retry_pr_answer();
            }
        })
    })
    .await
    {
        log::warn!(
            "Failed to record the resume attempt for {}: {:#}",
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
        let lead = if crate::minion_registry::is_pr_monitoring_command(&command) {
            "Continue working on this issue.".to_string()
        } else {
            continuation_prompt(&command, issue_num)
        };
        Some(format!("{lead} Additional instructions: {extra}"))
    } else {
        wake_reason
    };

    let (backend, start_phase) = match backend {
        Ok(resolved) => resolved,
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
        match remaining_timeout(deadline) {
            Some(remaining) => Some(remaining),
            // Deadline just passed between the check above and here — treat as expired
            None => return Err(expire(&minion.minion_id, deadline, waiting).await),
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
        unpushed,
        effective_timeout,
        no_watch,
        command,
        stored_prompt,
        _minion_lock: minion_lock,
    })
}

/// Handles a resume after the Minion's timeout deadline, and returns the error
/// to report. The Minion is marked failed, unless it was waiting for an answer:
/// that time isn't its fault, and a failed Minion's worktree can be cleaned up.
async fn expire(minion_id: &str, deadline: DateTime<Utc>, waiting: bool) -> anyhow::Error {
    let outcome = if waiting {
        // With a question on its PR it may just have been woken for the answer.
        // The Lab looks for answers to `Completed` Minions' questions only.
        let mid = minion_id.to_string();
        if let Err(e) = with_registry(move |reg| reg.revert_wake_if_monitoring(&mid)).await {
            log::warn!("Failed to restore {minion_id} to Completed: {e:#}");
        }
        revert_to_stopped(minion_id).await;
        "It is still waiting for an answer."
    } else {
        mark_minion_failed(minion_id).await;
        "Marking as failed."
    };
    deadline_error(minion_id, deadline, outcome)
}

/// The error for a resume after `deadline`; `outcome` says what becomes of the
/// Minion.
pub(crate) fn deadline_error(
    minion_id: &str,
    deadline: DateTime<Utc>,
    outcome: &str,
) -> anyhow::Error {
    anyhow::anyhow!(
        "Minion {minion_id} has passed its timeout deadline ({deadline}). {outcome}\n\
         To continue it anyway, run `gru resume {minion_id} --timeout <duration>`."
    )
}

/// The `--timeout` value for the time left until `deadline`, if any is left.
pub(crate) fn remaining_timeout(deadline: DateTime<Utc>) -> Option<String> {
    let seconds = (deadline - Utc::now()).num_seconds();
    (seconds > 0).then(|| format!("{seconds}s"))
}

/// The time `timeout` (a `--timeout` value) from now.
pub(crate) fn deadline_after(timeout: &str) -> Result<DateTime<Utc>> {
    chrono::TimeDelta::from_std(parse_timeout(timeout)?)
        .ok()
        .and_then(|delta| Utc::now().checked_add_signed(delta))
        .context("--timeout value is too large to represent")
}

/// The deadline to store after a resume with `--timeout`. A Minion without a
/// deadline doesn't gain one, and an existing one never moves earlier: a short
/// `--timeout` limits only this run, not when the Minion expires.
pub(crate) fn extend_deadline(
    current: Option<DateTime<Utc>>,
    extended: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    current.map(|current| extended.map_or(current, |extended| current.max(extended)))
}

/// Rejects `--prompt` when resuming from `start_phase` won't run the agent, so
/// the instructions aren't silently dropped.
fn check_prompt_reaches_agent(
    command: &str,
    start_phase: &OrchestrationPhase,
    minion_id: &str,
) -> Result<()> {
    if command == crate::commands::fix::ADOPT_COMMAND {
        bail!(
            "Minion {minion_id} is monitoring an adopted PR, so --prompt can't be passed to its \
             agent.\nRun `gru resume {minion_id}` without --prompt to continue monitoring, or \
             `gru attach {minion_id}` to give the agent instructions."
        );
    }
    if *start_phase > OrchestrationPhase::RunningAgent {
        bail!(
            "Minion {minion_id} already finished its agent phase, so --prompt can't be passed to \
             its agent.\nRun `gru resume {minion_id}` without --prompt to continue from there, or \
             `gru attach {minion_id}` to give the agent instructions."
        );
    }
    Ok(())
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
        unpushed,
        effective_timeout,
        no_watch,
        command,
        stored_prompt,
        _minion_lock,
    } = ctx;

    // Adopted PRs have their own pipeline: no implementation, no PR creation,
    // and no failure-path branch rescue (which force-pushes).
    if command == crate::commands::fix::ADOPT_COMMAND {
        let _tmux_guard = TmuxGuard::new(&format!("gru:{}", wt_ctx.minion_id));
        println!(
            "🔄 Resuming adopted Minion {} in autonomous mode...",
            wt_ctx.minion_id
        );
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
            unpushed,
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
        if result.question.is_some() {
            // run_agent_phase posted the question and set the phase.
            cleanup_registry(&wt_ctx.minion_id).await;
            return Ok(0);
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
    let mut pr_number = match create_pr_phase(&issue_ctx, &wt_ctx, &start_phase, false).await {
        Ok(pr) => pr,
        Err(e) => {
            cleanup_registry(&wt_ctx.minion_id).await;
            return Err(e);
        }
    };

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

    #[test]
    fn test_extend_deadline_only_moves_later() {
        let early = Utc::now();
        let late = early + chrono::Duration::hours(1);
        assert_eq!(extend_deadline(Some(early), Some(late)), Some(late));
        assert_eq!(extend_deadline(Some(late), Some(early)), Some(late));
        assert_eq!(extend_deadline(Some(early), None), Some(early));
        assert_eq!(extend_deadline(None, Some(late)), None);
    }

    #[test]
    fn test_check_prompt_reaches_agent() {
        for phase in [OrchestrationPhase::Setup, OrchestrationPhase::RunningAgent] {
            assert!(check_prompt_reaches_agent("do", &phase, "M001").is_ok());
        }
        for phase in [
            OrchestrationPhase::CreatingPr,
            OrchestrationPhase::MonitoringPr,
            OrchestrationPhase::Completed,
            OrchestrationPhase::Failed,
        ] {
            let err = check_prompt_reaches_agent("do", &phase, "M001").unwrap_err();
            assert!(err.to_string().contains("without --prompt"), "{err}");
        }
        // The adopted pipeline never forwards extra instructions.
        assert!(
            check_prompt_reaches_agent("adopt", &OrchestrationPhase::RunningAgent, "M001").is_err()
        );
    }

    /// End-to-end `handle_resume` runs against a temporary HOME, a real git
    /// checkout with an uncommitted change, and fake `gh` and `claude` binaries.
    #[cfg(unix)]
    mod end_to_end {
        use super::*;
        use crate::minion_registry::MinionInfo;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};

        const COMMIT: &str = "git commit -qam work";

        /// Runs only in the child process started by `run_in_child`, so
        /// changing its environment can't affect other tests.
        struct Fixture {
            home: PathBuf,
        }

        impl Fixture {
            /// Registers M001 as `Failed` in `failed_phase`, with an
            /// uncommitted change. `claude` logs its arguments, then runs
            /// `agent_script`.
            async fn new(failed_phase: OrchestrationPhase, agent_script: &str) -> Self {
                let home = PathBuf::from(std::env::var_os("HOME").unwrap());
                std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
                for role in ["AUTHOR", "COMMITTER"] {
                    std::env::set_var(format!("GIT_{role}_NAME"), "t");
                    std::env::set_var(format!("GIT_{role}_EMAIL"), "t@example.com");
                }
                Self::script(
                    &home.join("gh"),
                    r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in "pr create"*) echo https://github.com/o/r/pull/7 ;; esac"#,
                );
                Self::script(
                    &home.join("claude"),
                    &format!("printf '%s\\n' \"$*\" >> \"$HOME/claude.calls\"\n{agent_script}"),
                );

                let worktree = home.join(".gru/work/o/r/minion/issue-42-M001");
                let checkout = worktree.join("checkout");
                std::fs::create_dir_all(&checkout).unwrap();
                std::fs::write(checkout.join("file.txt"), "one").unwrap();
                for args in [
                    &["init", "-q"][..],
                    &["remote", "add", "origin", "https://github.com/o/r.git"],
                    &["add", "file.txt"],
                    &["commit", "-qm", "init"],
                ] {
                    let out = crate::git::git_output(&checkout, args).await.unwrap();
                    assert!(out.status.success(), "{args:?}: {out:?}");
                }
                std::fs::write(checkout.join("file.txt"), "two").unwrap();

                let info = MinionInfo {
                    repo: "o/r".to_string(),
                    worktree,
                    orchestration_phase: OrchestrationPhase::Failed,
                    failed_phase: Some(failed_phase),
                    no_watch: true,
                    ..crate::minion_registry::test_support::minion_info()
                };
                with_registry(move |reg| reg.register("M001".to_string(), info))
                    .await
                    .unwrap();
                Self { home }
            }

            fn script(path: &Path, body: &str) {
                std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }

            async fn commit(&self) {
                let checkout = self
                    .home
                    .join(".gru/work/o/r/minion/issue-42-M001/checkout");
                let out = crate::git::git_output(&checkout, &["commit", "-qam", "work"])
                    .await
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
            }

            async fn resume(&self, prompt: Option<&str>) -> Result<i32> {
                handle_resume("M001".to_string(), prompt.map(str::to_string), None, true).await
            }

            fn claude_calls(&self) -> String {
                std::fs::read_to_string(self.home.join("claude.calls")).unwrap_or_default()
            }

            fn claude_runs(&self) -> usize {
                self.claude_calls().matches("--resume").count()
            }

            fn gh_calls(&self) -> String {
                std::fs::read_to_string(self.home.join("gh.calls")).unwrap_or_default()
            }

            async fn info(&self) -> MinionInfo {
                with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                    .await
                    .unwrap()
            }
        }

        /// True in the parent process, which has nothing left to do.
        fn ran_in_child(test: &str) -> bool {
            let test = format!("commands::resume::tests::end_to_end::{test}");
            crate::github::fake_gh::run_in_child(&test, &[]).is_some()
        }

        async fn assert_agent_failure_continues(prompt: Option<&str>, expected: &str) {
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, COMMIT).await;
            assert_eq!(fx.resume(prompt).await.unwrap(), 0);

            assert_eq!(fx.claude_runs(), 1);
            assert!(
                fx.claude_calls().contains(expected),
                "{}",
                fx.claude_calls()
            );
            let gh = fx.gh_calls();
            assert!(gh.contains("pr create"), "{gh}");
            // The timeout left the issue blocked; finishing clears that.
            assert!(
                gh.contains(
                    "--add-label gru:done --remove-label gru:in-progress \
                     --remove-label gru:blocked --remove-label gru:failed"
                ),
                "{gh}"
            );
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
            assert_eq!(info.failed_phase, None);
            assert_eq!(info.pr.as_deref(), Some("7"));
        }

        #[tokio::test]
        async fn test_agent_failure_continues_session() {
            if ran_in_child("test_agent_failure_continues_session") {
                return;
            }
            assert_agent_failure_continues(None, "Continue working on issue #42").await;
        }

        #[tokio::test]
        async fn test_agent_failure_continues_session_with_prompt() {
            if ran_in_child("test_agent_failure_continues_session_with_prompt") {
                return;
            }
            assert_agent_failure_continues(Some("rerun the tests"), "rerun the tests").await;
        }

        #[tokio::test]
        async fn test_explicit_timeout_overrides_expired_deadline() {
            if ran_in_child("test_explicit_timeout_overrides_expired_deadline") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, COMMIT).await;
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.timeout_deadline = Some(Utc::now() - chrono::Duration::hours(1));
                })
            })
            .await
            .unwrap();

            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("--timeout"), "{err}");
            assert_eq!(fx.claude_runs(), 0);

            let resume = |timeout: &str| {
                handle_resume("M001".to_string(), None, Some(timeout.to_string()), true)
            };
            let err = resume("soon").await.unwrap_err();
            assert!(format!("{err:#}").contains("Invalid --timeout"), "{err:#}");
            assert!(fx.info().await.timeout_deadline.unwrap() < Utc::now());

            assert_eq!(resume("10m").await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 1);
            // Stored, so later resumes (by hand or by Lab) aren't refused.
            assert!(fx.info().await.timeout_deadline.unwrap() > Utc::now());
            assert_eq!(fx.resume(None).await.unwrap(), 0);
        }

        #[tokio::test]
        async fn test_uncommitted_changes_block_pr_creation() {
            if ran_in_child("test_uncommitted_changes_block_pr_creation") {
                return;
            }
            // The agent exits cleanly but never commits.
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, "").await;
            let event = serde_json::to_string(&crate::agent::TimestampedEvent {
                ts: None,
                event: crate::agent::AgentEvent::TextDelta {
                    text: "Which schema should I use?".to_string(),
                },
            })
            .unwrap();
            let events = fx
                .home
                .join(".gru/work/o/r/minion/issue-42-M001/events.jsonl");
            std::fs::write(events, format!("{event}\n")).unwrap();
            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("file.txt"), "{err}");

            assert_eq!(fx.claude_runs(), 2, "changes are handed back once");
            let gh = fx.gh_calls();
            assert!(!gh.contains("pr create"), "{gh}");
            assert!(!gh.contains("--add-label gru:done"), "{gh}");
            assert!(gh.contains("--add-label gru:blocked"), "{gh}");
            assert!(gh.contains("> Which schema should I use?"), "{gh}");
            // The next resume goes back to the agent.
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Failed);
            assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));
            assert_eq!(info.mode, MinionMode::Stopped);
        }

        #[tokio::test]
        async fn test_agent_commits_when_changes_are_handed_back() {
            if ran_in_child("test_agent_commits_when_changes_are_handed_back") {
                return;
            }
            let script = format!("if [ -f \"$HOME/ran\" ]; then {COMMIT}; fi; : > \"$HOME/ran\"");
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
            assert!(fx.gh_calls().contains("pr create"));
        }

        /// Claude stream events that report `n` input and output tokens.
        fn usage_script(n: u64) -> String {
            format!(
                r#"echo '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m","type":"message","role":"assistant","content":[],"model":"x","usage":{{"input_tokens":{n},"output_tokens":0}}}}}}}}'"#
            )
        }

        #[tokio::test]
        async fn test_handback_adds_up_token_usage() {
            if ran_in_child("test_handback_adds_up_token_usage") {
                return;
            }
            let script = format!(
                "if [ -f \"$HOME/ran\" ]; then {COMMIT}; {}; else : > \"$HOME/ran\"; {}; fi",
                usage_script(5),
                usage_script(100)
            );
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
            assert_eq!(fx.info().await.token_usage.unwrap().input_tokens, 105);
        }

        #[tokio::test]
        async fn test_failed_handback_reports_uncommitted_changes() {
            if ran_in_child("test_failed_handback_reports_uncommitted_changes") {
                return;
            }
            let script = "[ -f \"$HOME/ran\" ] && exit 7; : > \"$HOME/ran\"";
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 7);

            assert_eq!(fx.claude_runs(), 2);
            let gh = fx.gh_calls();
            assert!(gh.contains("file.txt"), "{gh}");
            assert!(gh.contains("that run failed: the agent stopped"), "{gh}");
            assert!(gh.contains("--add-label gru:blocked"), "{gh}");
            assert!(!gh.contains("--add-label gru:failed"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));
        }

        #[tokio::test]
        async fn test_failed_review_leaves_branch_and_issue_alone() {
            if ran_in_child("test_failed_review_leaves_branch_and_issue_alone") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, "exit 1").await;
            // A branch ahead of its base, with somewhere to push it.
            let checkout = fx.home.join(".gru/work/o/r/minion/issue-42-M001/checkout");
            let remote = fx.home.join("remote.git");
            let remote = remote.to_str().unwrap();
            for args in [
                &["init", "-q", "--bare", remote][..],
                &["remote", "set-url", "origin", remote],
                &["branch", "-M", "main"],
                &["checkout", "-qb", "feature"],
                &["commit", "-qam", "author's work"],
            ] {
                let out = crate::git::git_output(&checkout, args).await.unwrap();
                assert!(out.status.success(), "{args:?}: {out:?}");
            }
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.command = "review".to_string();
                    info.branch = "feature".to_string();
                })
            })
            .await
            .unwrap();

            assert_eq!(fx.resume(None).await.unwrap(), 1);
            assert_eq!(fx.resume(Some("check the tests")).await.unwrap(), 1);

            let claude = fx.claude_calls();
            assert_eq!(claude.matches("Review only: don't change").count(), 2);
            assert!(claude.contains("check the tests"), "{claude}");
            assert!(!claude.contains("Continue working on"), "{claude}");
            let gh = fx.gh_calls();
            assert!(!gh.contains("issue edit"), "{gh}");
            assert!(!gh.contains("issue comment"), "{gh}");
            let refs = crate::git::git_output(&checkout, &["ls-remote", "origin"])
                .await
                .unwrap();
            assert!(refs.status.success() && refs.stdout.is_empty(), "{refs:?}");
        }

        #[tokio::test]
        async fn test_failure_after_agent_phase_skips_agent() {
            if ran_in_child("test_failure_after_agent_phase_skips_agent") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::CreatingPr, COMMIT).await;
            fx.commit().await;

            // A prompt can't reach the agent, so nothing runs or changes, and an
            // archived Minion stays archived.
            with_registry(|reg| reg.update("M001", |info| info.archived_at = Some(Utc::now())))
                .await
                .unwrap();
            let before = serde_json::to_value(fx.info().await).unwrap();
            let err = fx.resume(Some("rerun the tests")).await.unwrap_err();
            assert!(err.to_string().contains("--prompt"), "{err}");
            let gh = fx.gh_calls();
            assert_eq!(gh.lines().count(), 1, "only looks for the branch: {gh}");
            assert!(gh.contains("git/ref/heads/"), "{gh}");
            assert_eq!(serde_json::to_value(fx.info().await).unwrap(), before);

            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 0);
            assert!(fx.gh_calls().contains("pr create"));
        }

        /// Puts the checkout on a branch with a commit that isn't on `main`, and
        /// makes `gh` report the branch as missing until `$HOME/pushed` exists.
        async fn unpushed(failed_phase: OrchestrationPhase, agent_script: &str) -> Fixture {
            let fx = Fixture::new(failed_phase, agent_script).await;
            let checkout = fx.home.join(".gru/work/o/r/minion/issue-42-M001/checkout");
            for args in [
                &["branch", "-M", "main"][..],
                &["checkout", "-qb", "minion/issue-42-M001"],
            ] {
                let out = crate::git::git_output(&checkout, args).await.unwrap();
                assert!(out.status.success(), "{args:?}: {out:?}");
            }
            Fixture::script(
                &fx.home.join("gh"),
                r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    *git/ref/heads/minion/issue-42-M001*)
        [ -f "$HOME/pushed" ] || { echo "gh: Not Found (HTTP 404)" >&2; exit 1; } ;;
    "pr create"*) echo https://github.com/o/r/pull/7 ;;
esac"#,
            );
            fx
        }

        /// Pushes the branch and describes the PR.
        const FINISH: &str = ": > \"$HOME/pushed\"; echo 'All done' > ../PR_DESCRIPTION.md";
        const NOT_PUSHED: &str = "the branch hasn't been pushed";

        fn assert_ready_pr(fx: &Fixture) {
            let gh = fx.gh_calls();
            assert!(gh.contains("pr create"), "{gh}");
            assert!(gh.contains("All done"), "{gh}");
            assert!(gh.contains("pr ready 7"), "{gh}");
        }

        #[tokio::test]
        async fn test_agent_is_told_once_to_push() {
            if ran_in_child("test_agent_is_told_once_to_push") {
                return;
            }
            let script = format!(
                "if [ -f \"$HOME/ran\" ]; then {FINISH}; else {COMMIT}; : > \"$HOME/ran\"; fi"
            );
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let session = fx.info().await.session_id;
            assert_eq!(fx.resume(None).await.unwrap(), 0);

            let claude = fx.claude_calls();
            assert_eq!(fx.claude_runs(), 2, "{claude}");
            assert_eq!(claude.matches(NOT_PUSHED).count(), 1, "{claude}");
            assert_eq!(claude.matches(&session).count(), 2, "{claude}");
            assert_ready_pr(&fx);
        }

        /// Uncommitted changes are handed back first; the push is separate.
        #[tokio::test]
        async fn test_agent_is_told_to_push_after_handback() {
            if ran_in_child("test_agent_is_told_to_push_after_handback") {
                return;
            }
            let script = format!(
                "if [ -f \"$HOME/two\" ]; then {FINISH}; \
                 elif [ -f \"$HOME/one\" ]; then {COMMIT}; : > \"$HOME/two\"; \
                 else : > \"$HOME/one\"; fi"
            );
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 3);
            assert_ready_pr(&fx);
        }

        #[tokio::test]
        async fn test_unpushed_branch_fails_and_resume_reruns_agent() {
            if ran_in_child("test_unpushed_branch_fails_and_resume_reruns_agent") {
                return;
            }
            let script = format!("[ -f \"$HOME/finish\" ] && {{ {FINISH}; }}; {COMMIT}; exit 0");
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("was not pushed"), "{err}");
            assert_eq!(fx.claude_runs(), 2, "told once, then given up");
            let gh = fx.gh_calls();
            assert!(!gh.contains("pr create"), "{gh}");
            assert!(!gh.contains("--add-label gru:blocked"), "{gh}");
            assert_eq!(
                fx.info().await.orchestration_phase,
                OrchestrationPhase::Failed
            );

            // Each resume runs the agent once, told right away what is missing.
            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("was not pushed"), "{err}");
            assert_eq!(fx.claude_runs(), 3);
            assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), 2);

            // The user's own instructions reach it too.
            std::fs::write(fx.home.join("finish"), "").unwrap();
            assert_eq!(fx.resume(Some("skip the review")).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 4);
            let claude = fx.claude_calls();
            assert!(claude.contains("skip the review"), "{claude}");
            assert_eq!(claude.matches(NOT_PUSHED).count(), 3, "{claude}");
            assert_ready_pr(&fx);
        }

        #[tokio::test]
        async fn test_branch_pushed_by_hand_skips_agent() {
            if ran_in_child("test_branch_pushed_by_hand_skips_agent") {
                return;
            }
            let script = format!("{COMMIT}; exit 0");
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            fx.resume(None).await.unwrap_err();
            assert_eq!(fx.claude_runs(), 2);

            std::fs::write(fx.home.join("pushed"), "").unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
            assert!(fx.gh_calls().contains("pr create"));
        }

        /// Gives the checkout a real remote, so a push by Gru would succeed.
        async fn add_remote(fx: &Fixture) -> PathBuf {
            let checkout = fx.home.join(".gru/work/o/r/minion/issue-42-M001/checkout");
            let remote = fx.home.join("remote.git");
            let remote = remote.to_str().unwrap();
            for args in [
                &["init", "-q", "--bare", remote][..],
                &["remote", "set-url", "origin", remote],
            ] {
                let out = crate::git::git_output(&checkout, args).await.unwrap();
                assert!(out.status.success(), "{args:?}: {out:?}");
            }
            checkout
        }

        async fn remote_refs(checkout: &Path) -> String {
            let out = crate::git::git_output(checkout, &["ls-remote", "origin"])
                .await
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        }

        /// A failed run ends with its process, which is this one here.
        async fn end_process() {
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.pid = None;
                    info.mode = MinionMode::Stopped;
                })
            })
            .await
            .unwrap();
        }

        /// Gru never pushes commits that the agent held back, however many runs
        /// fail, and each resume tells the agent that they aren't pushed.
        #[tokio::test]
        async fn test_failed_push_runs_leave_branch_unpushed() {
            if ran_in_child("test_failed_push_runs_leave_branch_unpushed") {
                return;
            }
            let script = format!(
                "if [ -f \"$HOME/finish\" ]; then {FINISH}; exit; fi\n\
                 [ -f \"$HOME/ran\" ] && exit 7; {COMMIT}; : > \"$HOME/ran\""
            );
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let checkout = add_remote(&fx).await;
            assert_eq!(fx.resume(None).await.unwrap(), 7);
            assert_eq!(fx.claude_runs(), 2);
            let gh = fx.gh_calls();
            assert!(gh.contains("stopped with 1 commit(s)"), "{gh}");
            assert!(gh.contains("gru resume M001"), "{gh}");

            for told in 2..4 {
                end_process().await;
                let info = fx.info().await;
                assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));
                assert!(info.branch_held_back);
                assert_eq!(fx.resume(None).await.unwrap(), 7);
                assert_eq!(fx.claude_runs(), told + 1);
                assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), told);
                assert_eq!(remote_refs(&checkout).await, "");
            }

            end_process().await;
            std::fs::write(fx.home.join("finish"), "").unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 5);
            assert_ready_pr(&fx);
            assert!(!fx.info().await.branch_held_back);
        }

        /// The agent ends its turn with a commit it didn't push, and the next run
        /// fails, whatever that run was for. Returns the prompts sent so far.
        async fn assert_held_back(first_run: &str, change: fn(&mut MinionInfo)) -> String {
            let script =
                format!("[ -f \"$HOME/ran\" ] && exit 7; : > \"$HOME/ran\"; {COMMIT}\n{first_run}");
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let checkout = add_remote(&fx).await;
            with_registry(move |reg| reg.update("M001", change))
                .await
                .unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 7);
            assert_eq!(fx.claude_runs(), 2);
            assert_eq!(remote_refs(&checkout).await, "");
            assert!(fx.info().await.branch_held_back);
            let gh = fx.gh_calls();
            assert!(gh.contains("stopped with 1 commit(s)"), "{gh}");
            let first_calls = fx.claude_calls();
            assert!(!first_calls.contains(NOT_PUSHED), "{first_calls}");

            end_process().await;
            assert_eq!(fx.resume(None).await.unwrap(), 7);
            assert_eq!(remote_refs(&checkout).await, "");
            assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), 1);
            first_calls
        }

        #[tokio::test]
        async fn test_failed_handback_leaves_branch_unpushed() {
            if ran_in_child("test_failed_handback_leaves_branch_unpushed") {
                return;
            }
            let claude = assert_held_back("echo three > file.txt", |_| {}).await;
            assert!(claude.contains("uncommitted changes to tracked files"));
        }

        #[tokio::test]
        async fn test_failed_question_refusal_leaves_branch_unpushed() {
            if ran_in_child("test_failed_question_refusal_leaves_branch_unpushed") {
                return;
            }
            let claude =
                assert_held_back(&question_script(), |info| info.no_questions = true).await;
            assert!(claude.contains("Gru didn't post your question"));
        }

        /// A quota stop isn't a failure, but the branch stays held back too.
        #[tokio::test]
        async fn test_quota_stop_leaves_branch_unpushed() {
            if ran_in_child("test_quota_stop_leaves_branch_unpushed") {
                return;
            }
            let script = format!(
                "if [ -f \"$HOME/ran\" ]; then echo '{{\"type\":\"result\",\"subtype\":\"success\",\
                 \"is_error\":true,\"result\":\"Claude AI usage limit reached\"}}'; exit 1; fi\n\
                 {COMMIT}; : > \"$HOME/ran\""
            );
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let checkout = add_remote(&fx).await;
            for told in 1..3 {
                assert_eq!(fx.resume(None).await.unwrap(), EXIT_QUOTA_EXHAUSTED);
                assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), told);
                assert_eq!(remote_refs(&checkout).await, "");
                let info = fx.info().await;
                assert_eq!(info.orchestration_phase, OrchestrationPhase::RunningAgent);
                assert!(info.branch_held_back);
            }
        }

        /// Once the branch is on GitHub, a failed run is rescued as usual.
        #[tokio::test]
        async fn test_branch_pushed_since_is_no_longer_held_back() {
            if ran_in_child("test_branch_pushed_since_is_no_longer_held_back") {
                return;
            }
            let script = format!("[ -f \"$HOME/ran\" ] && exit 7; {COMMIT}; : > \"$HOME/ran\"");
            let fx = unpushed(OrchestrationPhase::RunningAgent, &script).await;
            let checkout = add_remote(&fx).await;
            assert_eq!(fx.resume(None).await.unwrap(), 7);
            assert_eq!(remote_refs(&checkout).await, "");

            end_process().await;
            std::fs::write(fx.home.join("pushed"), "").unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 7);
            assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), 1);
            assert!(!fx.info().await.branch_held_back);
            assert!(remote_refs(&checkout).await.contains("issue-42-M001"));
        }

        #[tokio::test]
        async fn test_unknown_push_state_refuses_prompt() {
            if ran_in_child("test_unknown_push_state_refuses_prompt") {
                return;
            }
            let fx = unpushed(OrchestrationPhase::CreatingPr, "").await;
            fx.commit().await;
            Fixture::script(&fx.home.join("gh"), "echo 'HTTP 502' >&2; exit 1");
            let err = fx.resume(Some("skip the review")).await.unwrap_err();
            assert!(err.to_string().contains("--prompt"), "{err}");
            let err = fx.resume(None).await.unwrap_err();
            assert!(format!("{err:#}").contains("502"), "{err:#}");
            assert_eq!(fx.claude_runs(), 0);
        }

        /// `gru do` workers go back to the agent too.
        #[tokio::test]
        async fn test_worker_continues_unpushed_minion() {
            if ran_in_child("test_worker_continues_unpushed_minion") {
                return;
            }
            let fx = unpushed(OrchestrationPhase::CreatingPr, FINISH).await;
            fx.commit().await;
            let code = crate::commands::fix::handle_fix(
                "https://github.com/o/r/issues/42",
                worker_options(),
            )
            .await;
            assert_eq!(code.unwrap(), 0);
            assert_eq!(fx.claude_calls().matches(NOT_PUSHED).count(), 1);
            assert_ready_pr(&fx);
        }

        #[tokio::test]
        async fn test_no_commits_is_not_told_to_push() {
            if ran_in_child("test_no_commits_is_not_told_to_push") {
                return;
            }
            let script = "git checkout -q -- file.txt";
            let fx = unpushed(OrchestrationPhase::RunningAgent, script).await;
            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("no commits"), "{err}");
            assert_eq!(fx.claude_runs(), 1);
            let gh = fx.gh_calls();
            assert!(gh.contains("--add-label gru:blocked"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));
        }

        const QUESTION: &str = "**Question:** A or B?";

        /// Claude output whose final message ends with [`QUESTION`].
        fn question_script() -> String {
            let line = |event: serde_json::Value| {
                let line = serde_json::json!({"type": "stream_event", "event": event});
                format!("printf '%s\\n' '{line}'\n")
            };
            let text = format!("Hm.\n\n<gru-question>\n{QUESTION}\n</gru-question>");
            line(serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": text}
            })) + &line(serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 1}
            }))
        }

        /// Asks in the first run, then commits.
        fn ask_then_commit() -> String {
            format!(
                "if [ -f \"$HOME/ran\" ]; then {COMMIT}; exit; fi\n: > \"$HOME/ran\"\n{}",
                question_script()
            )
        }

        const WAITING_EDIT: &str = "issue edit 42 --repo o/r --add-label gru:waiting \
             --remove-label gru:in-progress --remove-label gru:blocked --remove-label gru:failed";

        #[tokio::test]
        async fn test_question_pauses_issue_until_resumed() {
            if ran_in_child("test_question_pauses_issue_until_resumed") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            let session = fx.info().await.session_id;
            assert_eq!(fx.resume(None).await.unwrap(), 0);

            assert_eq!(fx.claude_runs(), 1, "uncommitted work isn't handed back");
            let gh = fx.gh_calls();
            assert!(
                gh.contains("<!-- gru:question minion_id=M001 n=1 -->"),
                "{gh}"
            );
            assert!(gh.contains(QUESTION), "{gh}");
            assert!(gh.contains(WAITING_EDIT), "{gh}");
            assert!(!gh.contains("--add-label gru:blocked"), "{gh}");
            assert!(!gh.contains("pr create"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!(info.questions_asked, 1);
            assert_eq!(info.attempt_count, 0);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
            assert_eq!(info.session_id, session);
            let minion_dir = fx.home.join(".gru/work/o/r/minion/issue-42-M001");
            let file = std::fs::read_to_string(minion_dir.join("checkout/file.txt")).unwrap();
            assert_eq!(file, "two");
            let events = std::fs::read_to_string(minion_dir.join("events.jsonl")).unwrap();
            assert!(
                events.lines().any(|line| {
                    serde_json::from_str::<crate::agent::TimestampedEvent>(line).is_ok_and(|e| {
                        e.event
                            == crate::agent::AgentEvent::Question {
                                n: 1,
                                text: QUESTION.to_string(),
                            }
                    })
                }),
                "{events}"
            );

            // The next run says nothing; the old question isn't asked again.
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
            assert!(fx.claude_calls().contains("You stopped to ask a question"));
            let gh = fx.gh_calls();
            assert!(
                gh.contains("--add-label gru:in-progress --remove-label gru:waiting"),
                "{gh}"
            );
            assert_eq!(gh.matches("<!-- gru:question").count(), 1, "{gh}");
            assert!(gh.contains("pr create"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
        }

        #[tokio::test]
        async fn test_question_creates_missing_label() {
            if ran_in_child("test_question_creates_missing_label") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            Fixture::script(
                &fx.home.join("gh"),
                r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "label create gru:waiting"*) : > "$HOME/label" ;;
    *"--add-label gru:waiting"*)
        [ -f "$HOME/label" ] || { echo "'gru:waiting' not found" >&2; exit 1; } ;;
esac"#,
            );
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let gh = fx.gh_calls();
            assert!(gh.contains("label create gru:waiting"), "{gh}");
            assert_eq!(gh.matches(WAITING_EDIT).count(), 2, "{gh}");
        }

        #[tokio::test]
        async fn test_unposted_question_can_be_asked_again() {
            if ran_in_child("test_unposted_question_can_be_asked_again") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            Fixture::script(
                &fx.home.join("gh"),
                r#"case "$*" in *gru:question*) exit 1 ;; esac"#,
            );
            assert!(fx.resume(None).await.is_err());
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Failed);
            assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));
            assert_eq!(info.questions_left(), 3, "nobody saw the question");
            assert!(!info.answer_pending);

            // GitHub is back: the session continues and asks again.
            Fixture::script(
                &fx.home.join("gh"),
                r#"printf '%s\n' "$*" >> "$HOME/gh.calls""#,
            );
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let gh = fx.gh_calls();
            assert!(
                gh.contains("<!-- gru:question minion_id=M001 n=2 -->"),
                "{gh}"
            );
            assert!(gh.contains("(1 of at most 3)"), "{gh}");
            assert_eq!(fx.info().await.questions_left(), 2);
        }

        #[tokio::test]
        async fn test_interrupted_resume_still_mentions_question() {
            if ran_in_child("test_interrupted_resume_still_mentions_question") {
                return;
            }
            // Asks, fails, then commits.
            let script = format!(
                "if [ -f \"$HOME/failed\" ]; then {COMMIT}; exit; fi\n\
                 if [ -f \"$HOME/ran\" ]; then : > \"$HOME/failed\"; exit 1; fi\n\
                 : > \"$HOME/ran\"\n{}",
                question_script()
            );
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.resume(None).await.unwrap(), 1);
            // A failed run leaves it waiting; one that is killed doesn't.
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
            assert!(info.answer_pending);
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.set_phase(OrchestrationPhase::RunningAgent)
                })
            })
            .await
            .unwrap();

            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let claude = fx.claude_calls();
            assert_eq!(fx.claude_runs(), 3, "{claude}");
            assert_eq!(
                claude.matches("You stopped to ask a question").count(),
                2,
                "{claude}"
            );
            assert!(!fx.info().await.answer_pending);
        }

        /// A `gh` that lists question 1 of M001 on issue #42, then replies by a
        /// maintainer, a bot, and Gru, and another by the maintainer.
        fn gh_with_replies(fx: &Fixture) {
            let comment = |id: u64, author: &str, body: &str| {
                let author_type = if author == "ci" { "Bot" } else { "User" };
                serde_json::json!({
                    "id": id, "body": body, "author": author,
                    "author_type": author_type, "association": "OWNER",
                })
                .to_string()
            };
            let comments = [
                comment(
                    1,
                    "me",
                    "<!-- gru:question minion_id=M001 n=1 -->\nM001 asks\n\nA or B?",
                ),
                comment(2, "me", "Take B"),
                comment(3, "ci", "Build is green"),
                comment(4, "me", "Hello from Gru\n\n<sub>🤖 M002</sub>"),
                comment(5, "me", "and add tests"),
            ];
            std::fs::write(fx.home.join("comments"), comments.join("\n")).unwrap();
            Fixture::script(
                &fx.home.join("gh"),
                r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    *issues/42/comments*) cat "$HOME/comments" ;;
    "pr create"*) echo https://github.com/o/r/pull/7 ;;
esac"#,
            );
        }

        fn answers(fx: &Fixture) -> Vec<(u64, String, String)> {
            let events = fx
                .home
                .join(".gru/work/o/r/minion/issue-42-M001/events.jsonl");
            std::fs::read_to_string(events)
                .unwrap()
                .lines()
                .filter_map(|line| {
                    let event = serde_json::from_str::<crate::agent::TimestampedEvent>(line);
                    match event.ok()?.event {
                        crate::agent::AgentEvent::Answer {
                            n: 1,
                            comment_id,
                            author,
                            text,
                        } => Some((comment_id, author, text)),
                        _ => None,
                    }
                })
                .collect()
        }

        #[tokio::test]
        async fn test_replies_reach_the_agent() {
            if ran_in_child("test_replies_reach_the_agent") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            let session = fx.info().await.session_id;
            Fixture::script(
                &fx.home.join("gh"),
                r#"case "$*" in *gru:question*) echo "https://github.com/o/r/issues/42#issuecomment-1" ;; esac"#,
            );
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.info().await.question_comment_id, Some(1));
            gh_with_replies(&fx);
            assert_eq!(fx.resume(None).await.unwrap(), 0);

            let claude = fx.claude_calls();
            assert_eq!(claude.matches(&session).count(), 2, "{claude}");
            for part in [
                "Your question was:\n\n> A or B?",
                "me (OWNER) wrote:\n\n> Take B",
                "> and add tests",
            ] {
                assert!(claude.contains(part), "{part}: {claude}");
            }
            assert!(!claude.contains("Build is green"), "{claude}");
            assert!(!fx.gh_calls().contains("gru:no-answer"));
            assert!(!claude.contains("Hello from Gru"), "{claude}");
            let expected = [(2, "Take B"), (5, "and add tests")]
                .map(|(id, t)| (id, "me".to_string(), t.to_string()));
            assert_eq!(answers(&fx), expected);
            let gh = fx.gh_calls();
            assert!(gh.contains("--add-label gru:in-progress"), "{gh}");
            assert!(!fx.info().await.answer_pending);
        }

        /// Nobody answers. The first run after the question fails, the next one
        /// finishes the work.
        #[tokio::test]
        async fn test_unanswered_question_goes_with_default() {
            if ran_in_child("test_unanswered_question_goes_with_default") {
                return;
            }
            let script = format!(
                "echo >> \"$HOME/runs\"\n\
                 case $(grep -c '' \"$HOME/runs\") in 2) exit 7 ;; 3) {COMMIT}; exit ;; esac\n{}",
                question_script()
            );
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            Fixture::script(
                &fx.home.join("gh"),
                r#"case "$*" in *gru:question*) echo "https://github.com/o/r/issues/42#issuecomment-1" ;; esac"#,
            );
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            gh_with_replies(&fx);
            let comment = |id: u64, body: &str| {
                serde_json::json!({
                    "id": id, "body": body, "author": "me", "author_type": "User",
                    "association": "OWNER",
                    "created_at": Utc::now() - chrono::Duration::minutes(45),
                })
                .to_string()
            };
            let question = "<!-- gru:question minion_id=M001 n=1 -->\nM001 asks\n\n\
                            A or B?\n\n**Default:** Take A";
            let mut comments = comment(1, question);
            std::fs::write(fx.home.join("comments"), &comments).unwrap();

            assert_eq!(fx.resume(None).await.unwrap(), 7);
            let notice = "<!-- gru:no-answer minion_id=M001 n=1 -->";
            let gh = fx.gh_calls();
            assert!(gh.contains(notice), "{gh}");
            assert!(gh.contains("No answer after 45 min; proceeding with the default:\n\n> Take A"));
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!(info.failed_answer, Some(1), "the timeout applies once");

            comments += &format!("\n{}", comment(2, notice));
            std::fs::write(fx.home.join("comments"), &comments).unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.gh_calls().matches(notice).count(), 1, "said once");
            let claude = fx.claude_calls();
            assert_eq!(claude.matches("Nobody answered it.").count(), 2, "{claude}");
            assert!(!fx.info().await.answer_pending);
            let events = fx
                .home
                .join(".gru/work/o/r/minion/issue-42-M001/events.jsonl");
            let events = std::fs::read_to_string(events).unwrap();
            let logged = |line: &str| {
                serde_json::from_str::<crate::agent::TimestampedEvent>(line).is_ok_and(|e| {
                    e.event
                        == crate::agent::AgentEvent::NoAnswer {
                            n: 1,
                            default: Some("Take A".to_string()),
                        }
                })
            };
            assert_eq!(events.lines().filter(|l| logged(l)).count(), 2, "{events}");
        }

        /// The answer came with `--prompt`, but that run was cut off. The next
        /// one must not claim that nobody answered.
        #[tokio::test]
        async fn test_answer_by_prompt_is_not_overridden() {
            if ran_in_child("test_answer_by_prompt_is_not_overridden") {
                return;
            }
            let script = format!(
                "echo >> \"$HOME/runs\"\n\
                 case $(grep -c '' \"$HOME/runs\") in 2) exit 7 ;; 3) {COMMIT}; exit ;; esac\n{}",
                question_script()
            );
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert!(!fx.info().await.input_since_question);
            gh_with_replies(&fx);
            let comments = std::fs::read_to_string(fx.home.join("comments")).unwrap();
            let question = comments.lines().next().unwrap();
            std::fs::write(fx.home.join("comments"), question).unwrap();

            assert_eq!(fx.resume(Some("Use C")).await.unwrap(), 7);
            assert!(fx.info().await.input_since_question);
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let claude = fx.claude_calls();
            assert!(
                claude.contains("If you already have the answer"),
                "{claude}"
            );
            assert!(!claude.contains("Nobody answered"), "{claude}");
            assert!(!fx.gh_calls().contains("gru:no-answer"));
        }

        /// Without GitHub the assumption can't be recorded, so the agent must not
        /// start.
        #[tokio::test]
        async fn test_unrecorded_assumption_keeps_minion_waiting() {
            if ran_in_child("test_unrecorded_assumption_keeps_minion_waiting") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let question = serde_json::json!({
                "id": 1, "author": "me", "author_type": "User", "association": "OWNER",
                "body": "<!-- gru:question minion_id=M001 n=1 -->\nM001 asks\n\nA or B?",
            });
            std::fs::write(fx.home.join("comments"), question.to_string()).unwrap();
            let gh = |failing: &str| {
                Fixture::script(
                    &fx.home.join("gh"),
                    &format!(
                        r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    {failing}) echo "HTTP 404" >&2; exit 1 ;;
    *issues/42/comments*) cat "$HOME/comments" ;;
    "pr create"*) echo https://github.com/o/r/pull/7 ;;
esac"#
                    ),
                );
            };
            std::fs::remove_file(fx.home.join("gh.calls")).unwrap();
            for (failing, error) in [
                ("*issues/42/comments*", "Failed to read the replies"),
                ("*gru:no-answer*", "Failed to say on issue #42"),
            ] {
                gh(failing);
                let err = format!("{:#}", fx.resume(None).await.unwrap_err());
                assert!(err.contains(error), "{err}");
                assert_eq!(fx.claude_runs(), 1, "the agent isn't started");
                let info = fx.info().await;
                assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
                assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
                assert!(info.answer_pending);
                assert!(!fx.gh_calls().contains("--add-label"), "{}", fx.gh_calls());
            }

            gh("none");
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
            assert!(!fx.info().await.answer_pending);
        }

        #[tokio::test]
        async fn test_prompt_of_unstarted_agent_is_no_input() {
            if ran_in_child("test_prompt_of_unstarted_agent_is_no_input") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let claude = fx.home.join("claude");
            std::fs::rename(&claude, fx.home.join("claude.off")).unwrap();
            let err = fx.resume(Some("Use C")).await.unwrap_err();
            assert!(format!("{err:#}").contains("didn't start"), "{err:#}");
            assert!(!fx.info().await.input_since_question);

            // Input the agent did get before still counts.
            with_registry(|reg| reg.update("M001", |info| info.input_since_question = true))
                .await
                .unwrap();
            assert!(fx.resume(Some("Use C")).await.is_err());
            assert!(fx.info().await.input_since_question);
        }

        #[tokio::test]
        async fn test_failed_answer_run_keeps_waiting() {
            if ran_in_child("test_failed_answer_run_keeps_waiting") {
                return;
            }
            let script = format!(
                "[ -f \"$HOME/ran\" ] && exit 7; : > \"$HOME/ran\"\n{}",
                question_script()
            );
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &script).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            gh_with_replies(&fx);
            std::fs::remove_file(fx.home.join("gh.calls")).unwrap();
            assert_eq!(fx.resume(Some("Use C")).await.unwrap(), 7);
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert!(
                info.failed_answer < Some(2),
                "the agent never got the replies"
            );
            assert_eq!(fx.resume(None).await.unwrap(), 7);

            let gh = fx.gh_calls();
            assert!(gh.contains("The agent stopped with exit status: 7"), "{gh}");
            let back = gh.rfind("--add-label gru:waiting").unwrap();
            assert!(back > gh.find("--add-label gru:in-progress").unwrap());
            assert!(!gh.contains("--add-label gru:failed"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
            assert!(info.answer_pending);
            assert_eq!(info.failed_answer, Some(5), "the Lab waits for a newer one");
        }

        /// A `gh` whose issue #42 has `labels`, and that fails on `failing` calls.
        fn gh_with_labels(fx: &Fixture, labels: &[&str], failing: &str) {
            let labels: Vec<_> = labels
                .iter()
                .map(|l| serde_json::json!({"name": l}))
                .collect();
            let issue = serde_json::json!({"title": "t", "body": "", "labels": labels});
            Fixture::script(
                &fx.home.join("gh"),
                &format!(
                    r#"printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    {failing}) echo "failed" >&2; exit 1 ;;
    "pr create"*) echo https://github.com/o/r/pull/7 ;;
    "issue view"*) echo '{issue}' ;;
esac"#
                ),
            );
        }

        #[tokio::test]
        async fn test_leftover_waiting_label_is_removed_with_pr() {
            if ran_in_child("test_leftover_waiting_label_is_removed_with_pr") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, COMMIT).await;
            gh_with_labels(&fx, &["gru:waiting", "bug"], "none");
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let gh = fx.gh_calls();
            assert!(
                gh.contains(
                    "issue edit 42 --repo o/r --add-label gru:done --remove-label gru:waiting\n"
                ),
                "{gh}"
            );
        }

        /// The repo may not have `gru:blocked` or `gru:failed` at all.
        #[tokio::test]
        async fn test_question_removes_only_present_labels() {
            if ran_in_child("test_question_removes_only_present_labels") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            gh_with_labels(&fx, &["gru:in-progress"], "none");
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let gh = fx.gh_calls();
            assert!(
                gh.contains("--add-label gru:waiting --remove-label gru:in-progress\n"),
                "{gh}"
            );
        }

        #[tokio::test]
        async fn test_minion_keeps_waiting_if_label_stays() {
            if ran_in_child("test_minion_keeps_waiting_if_label_stays") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            gh_with_labels(&fx, &["gru:waiting"], r#"*"--remove-label gru:waiting"*"#);
            let err = fx.resume(None).await.unwrap_err();
            assert!(format!("{err:#}").contains("gru:waiting"), "{err:#}");
            assert_eq!(fx.claude_runs(), 1, "the agent isn't started");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
            assert!(info.answer_pending);

            gh_with_labels(&fx, &["gru:waiting"], "none");
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 2);
        }

        #[tokio::test]
        async fn test_question_of_review_is_ignored() {
            if ran_in_child("test_question_of_review_is_ignored") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            with_registry(|reg| reg.update("M001", |info| info.command = "review".to_string()))
                .await
                .unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            assert_eq!(fx.claude_runs(), 1);
            let gh = fx.gh_calls();
            assert!(!gh.contains("gru:question"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
        }

        #[tokio::test]
        async fn test_fresh_session_is_told_about_question() {
            if ran_in_child("test_fresh_session_is_told_about_question") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, COMMIT).await;
            // Asked, but the backend never reported a session to resume.
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.set_phase(OrchestrationPhase::Waiting);
                    info.answer_pending = true;
                    info.session_established = Some(false);
                })
            })
            .await
            .unwrap();
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            let claude = fx.claude_calls();
            assert_eq!(fx.claude_runs(), 0, "{claude}");
            assert!(
                claude.contains("contains `<!-- gru:question minion_id=M001 `"),
                "{claude}"
            );
            assert!(!fx.info().await.answer_pending);
        }

        /// `gru do 42` on a Minion waiting for an answer. The spawned worker is
        /// this test binary, which rejects the arguments.
        #[tokio::test]
        async fn test_do_continues_waiting_minion_like_resume() {
            if ran_in_child("test_do_continues_waiting_minion_like_resume") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, "").await;
            std::fs::write(
                fx.home.join(".gru/config.toml"),
                "[agent]\nquestions = false\n",
            )
            .unwrap();
            assert!(!crate::config::questions_enabled(("github.com", "o", "r")));
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.set_phase(OrchestrationPhase::Waiting);
                    info.timeout_deadline = Some(Utc::now() - chrono::Duration::hours(1));
                })
            })
            .await
            .unwrap();
            let run = |timeout: Option<&str>, no_questions: bool| {
                let opts = crate::commands::fix::FixOptions {
                    timeout: timeout.map(str::to_string),
                    review_timeout: None,
                    monitor_timeout: None,
                    quiet: true,
                    force_new: false,
                    agent: None,
                    no_watch: true,
                    auto_merge: false,
                    detach: true,
                    discuss: false,
                    ignore_deps: true,
                    no_questions,
                    worker: None,
                };
                crate::commands::fix::handle_fix("https://github.com/o/r/issues/42", opts)
            };

            let err = run(None, false).await.unwrap_err();
            assert!(err.to_string().contains("--timeout"), "{err}");
            let log = fx.home.join(".gru/work/o/r/minion/issue-42-M001/gru.log");
            assert!(!log.exists(), "no worker was started");

            assert_eq!(run(Some("10m"), false).await.unwrap(), 0);
            assert!(log.exists());
            let info = fx.info().await;
            assert!(info.timeout_deadline.unwrap() > Utc::now());
            assert_eq!(info.attempt_count, 0);
            assert!(!info.no_questions, "the config is for new Minions");
        }

        #[tokio::test]
        async fn test_waiting_minion_survives_expired_deadline() {
            if ran_in_child("test_waiting_minion_survives_expired_deadline") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            assert_eq!(fx.resume(None).await.unwrap(), 0);
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.timeout_deadline = Some(Utc::now() - chrono::Duration::hours(1));
                })
            })
            .await
            .unwrap();

            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("--timeout"), "{err}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));

            let timeout = Some("10m".to_string());
            let code = handle_resume("M001".to_string(), None, timeout, true).await;
            assert_eq!(code.unwrap(), 0);
            assert!(fx.claude_calls().contains("You stopped to ask a question"));
        }

        /// The same for a question on its PR, which the Lab just woke it for.
        #[tokio::test]
        async fn test_pr_question_survives_expired_deadline() {
            if ran_in_child("test_pr_question_survives_expired_deadline") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::MonitoringPr, "").await;
            with_registry(|reg| {
                reg.update("M001", |info| {
                    info.pr = Some("7".to_string());
                    info.set_phase(OrchestrationPhase::MonitoringPr);
                    info.timeout_deadline = Some(Utc::now() - chrono::Duration::hours(1));
                    info.pr_question = Some(crate::minion_registry::PrQuestion {
                        n: 1,
                        text: "A or B?".to_string(),
                        comment_id: Some(1),
                        failed_answer: Some(2),
                        asked_at: None,
                        other_input: false,
                    });
                })
            })
            .await
            .unwrap();

            let err = fx.resume(None).await.unwrap_err();
            assert!(err.to_string().contains("still waiting"), "{err}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
            assert_eq!(info.pr_question.unwrap().failed_answer, Some(2));

            let timeout = Some("10m".to_string());
            let code = handle_resume("M001".to_string(), None, timeout, true).await;
            assert_eq!(code.unwrap(), 0);
            let info = fx.info().await;
            assert!(info.timeout_deadline.unwrap() > Utc::now());
            assert_eq!(info.pr_question.unwrap().failed_answer, None, "tried again");
        }

        /// Options of the `gru do` worker process for M001.
        fn worker_options() -> crate::commands::fix::FixOptions {
            crate::commands::fix::FixOptions {
                timeout: None,
                review_timeout: None,
                monitor_timeout: None,
                quiet: true,
                force_new: false,
                agent: None,
                no_watch: true,
                auto_merge: false,
                detach: false,
                discuss: false,
                ignore_deps: true,
                no_questions: false,
                worker: Some("M001".to_string()),
            }
        }

        #[tokio::test]
        async fn test_worker_exits_after_question() {
            if ran_in_child("test_worker_exits_after_question") {
                return;
            }
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &question_script()).await;
            let issue = "https://github.com/o/r/issues/42";
            let code = crate::commands::fix::handle_fix(issue, worker_options()).await;
            assert_eq!(code.unwrap(), 0);
            assert!(fx.gh_calls().contains(WAITING_EDIT), "{}", fx.gh_calls());
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
            assert_eq!((info.mode, info.pid), (MinionMode::Stopped, None));
        }

        /// The agent asks although it may not: it is told to go on, and does.
        async fn assert_question_ignored(change: fn(&mut MinionInfo)) {
            let fx = Fixture::new(OrchestrationPhase::RunningAgent, &ask_then_commit()).await;
            with_registry(move |reg| reg.update("M001", change))
                .await
                .unwrap();
            let asked = fx.info().await.questions_asked;
            assert_eq!(fx.resume(None).await.unwrap(), 0);

            let claude = fx.claude_calls();
            assert_eq!(fx.claude_runs(), 2, "{claude}");
            assert!(claude.contains("Don't ask any more questions"), "{claude}");
            assert!(claude.contains("Gru didn't post your question"), "{claude}");
            let gh = fx.gh_calls();
            assert!(!gh.contains("gru:question"), "{gh}");
            assert!(!gh.contains("gru:waiting"), "{gh}");
            assert!(gh.contains("pr create"), "{gh}");
            let info = fx.info().await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
            assert_eq!(info.questions_asked, asked);
        }

        #[tokio::test]
        async fn test_fourth_question_is_ignored() {
            if ran_in_child("test_fourth_question_is_ignored") {
                return;
            }
            assert_question_ignored(|info| info.questions_asked = 3).await;
        }

        #[tokio::test]
        async fn test_no_questions_ignores_question() {
            if ran_in_child("test_no_questions_ignores_question") {
                return;
            }
            assert_question_ignored(|info| info.no_questions = true).await;
        }
    }
}
