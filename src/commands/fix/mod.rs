mod adopt;
mod agent;
mod helpers;
pub(crate) mod monitor;
mod pr;
pub(crate) mod question;
mod resolve;
mod types;
mod worker;
mod worktree;

// Re-export public API used by other modules (e.g., resume.rs)
pub(crate) use adopt::{handle_adopt, run_adopted_pipeline, AdoptOptions, ADOPT_COMMAND};
pub(crate) use agent::{continuation_prompt, EXTRA_CONTEXT_FILENAME, PROMPT_FILENAME};
pub(crate) use helpers::update_orchestration_phase;
pub(crate) use pr::format_changes;
pub(crate) use question::{
    format_wait, report_expired_on_pr, report_missing_question, report_unstarted_resume,
    QuestionThread, Replies,
};
pub(crate) use resolve::fetch_issue_details;
use resolve::{check_existing_minions, claim_issue, resolve_issue};
use types::ExistingMinionCheck;
pub use types::FixOptions;
pub(crate) use types::{IssueContext, WorktreeContext};
pub(crate) use worker::{
    agent_exit_code, create_pr_phase, effective_start_phase, monitor_pr_phase, run_agent_phase,
    stopped_before_push, AgentPhasePrompts,
};
use worktree::setup_worktree;

use crate::agent_registry;
use crate::agent_runner::{
    is_stuck_or_timeout_error, parse_timeout, EXIT_ALREADY_RUNNING, EXIT_CODE_SIGNAL_TERMINATED,
    EXIT_QUOTA_EXHAUSTED,
};
use crate::commands::resume::{deadline_after, deadline_error, extend_deadline, remaining_timeout};
use crate::minion_lock::MinionLock;
use crate::minion_registry::{with_registry, MinionMode, OrchestrationPhase};
use crate::session_claim::SessionClaimError;
use crate::tmux::TmuxGuard;
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::path::Path;
use tokio::time::Duration;
use uuid::Uuid;

/// Spawns the current binary as a background worker process.
///
/// The worker runs with `--worker <minion_id>` and inherits all other flags.
/// Stdout/stderr are redirected to `gru.log` in the minion directory.
/// Returns the child PID on success.
async fn spawn_worker(
    issue: &str,
    minion_id: &str,
    minion_dir: &Path,
    opts: &FixOptions,
    handoff_lock: Option<MinionLock>,
) -> Result<crate::log_viewer::WorkerProcess> {
    let gru_exe = std::env::current_exe().context("Failed to determine gru executable path")?;

    let log_path = minion_dir.join("gru.log");
    let log_file = std::fs::File::create(&log_path)
        .with_context(|| format!("Failed to create log file: {}", log_path.display()))?;
    let stderr_file = log_file
        .try_clone()
        .context("Failed to clone log file handle")?;

    let mut cmd = std::process::Command::new(gru_exe);
    cmd.arg("do").arg(issue);
    cmd.arg("--worker").arg(minion_id);

    // Forward relevant flags
    if let Some(ref t) = opts.timeout {
        cmd.arg("--timeout").arg(t);
    }
    if let Some(ref t) = opts.review_timeout {
        cmd.arg("--review-timeout").arg(t);
    }
    if let Some(ref t) = opts.monitor_timeout {
        cmd.arg("--monitor-timeout").arg(t);
    }
    if opts.force_new {
        cmd.arg("--force-new");
    }
    // Always forward the resolved agent name explicitly; callers must fill in
    // `opts.agent` before spawning, and a missing value is an error rather
    // than a silently dropped flag. The worker must not re-derive it from
    // config, since `opts.agent` may already reflect an
    // explicit `--agent` override or a config-resolved default that happens to
    // equal the compile-time DEFAULT_AGENT, and the worker's own config lookup
    // isn't guaranteed to agree (e.g. it re-reads ~/.gru/config.toml, which can
    // have changed, or differ from a `gru lab --config <path>` the parent used).
    let agent = opts
        .agent
        .as_deref()
        .context("spawn_worker requires a resolved agent name in opts.agent")?;
    cmd.arg("--agent").arg(agent);
    if opts.no_watch {
        cmd.arg("--no-watch");
    }
    if opts.auto_merge {
        cmd.arg("--auto-merge");
    }
    if opts.quiet {
        cmd.arg("--quiet");
    }
    if opts.ignore_deps {
        cmd.arg("--ignore-deps");
    }

    // Hand the worker the ports this process has learned (issue #938).
    crate::github::forward_gh_endpoints(&mut cmd);

    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::from(log_file));
    cmd.stderr(std::process::Stdio::from(stderr_file));

    // Hand the launcher's minion lock to the worker (issue #977): the flock
    // lives on the open file description, so the worker keeps the minion
    // protected after the launcher drops its copy.
    cmd.env_remove(crate::minion_lock::INHERITED_LOCK_FD_ENV);
    // Where fd handoff is unsupported, release the launcher's guard before
    // spawning so the worker's own acquire can't contend with it.
    #[cfg(not(unix))]
    let handoff_lock = {
        log::debug!("minion lock handoff unsupported on this platform; releasing before spawn");
        drop(handoff_lock);
        None::<MinionLock>
    };
    #[cfg(unix)]
    let lock_fd = handoff_lock.as_ref().map(|l| l.raw_fd());
    #[cfg(not(unix))]
    let _ = &handoff_lock;
    #[cfg(unix)]
    if let Some(fd) = lock_fd {
        cmd.env(crate::minion_lock::INHERITED_LOCK_FD_ENV, fd.to_string());
    }

    // Create a new session so the worker survives terminal close / SIGHUP
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Runs in the child only: let the lock fd survive exec. Only
                // `setsid` and `fcntl` are called here, both async-signal-safe
                // (required between fork and exec).
                if let Some(fd) = lock_fd {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .context("Failed to spawn background worker process")?;
    // The worker now holds its own copy of the lock (or, if adoption fails,
    // will acquire it itself). Release the launcher's guard right away so the
    // fallback acquire doesn't contend with us during the registry update below.
    drop(handoff_lock);
    let pid = child.id();
    let start_time = crate::minion_registry::get_process_start_time(pid);

    // Reap child in background to prevent zombie processes
    std::thread::spawn(move || {
        let _ = child.wait_with_output();
    });

    // Record worker PID in registry
    let mid = minion_id.to_string();
    if let Err(e) = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.pid = Some(pid);
            info.pid_start_time = start_time;
            info.mode = MinionMode::Autonomous;
            info.last_activity = Utc::now();
        })
    })
    .await
    {
        log::warn!("Failed to record worker PID in registry: {:#}", e);
    }

    Ok(crate::log_viewer::WorkerProcess { pid, start_time })
}

/// Max re-resolutions when the resume lock is taken by someone else (~10s).
const MAX_RESUME_LOCK_RETRIES: u32 = 20;

/// Re-validates a resumable Minion under its lock, using the fresh registry
/// entry (not the pre-lock snapshot). Returns why it can't be resumed (entry
/// removed by `gru clean`, already terminal because Lab can finish a Minion
/// without its lock, or checkout gone), or `None`.
async fn resume_blocker(minion_id: &str) -> Result<Option<String>> {
    let id = minion_id.to_string();
    let Some(current) = with_registry(move |reg| Ok(reg.get(&id).cloned())).await? else {
        return Ok(Some("its registry entry was removed".to_string()));
    };
    if current.orchestration_phase.is_terminal() {
        return Ok(Some("it already finished".to_string()));
    }
    let ws = crate::workspace::Workspace::global().context("Failed to initialize workspace")?;
    Ok(current.missing_checkout_reason(ws.work()))
}

/// Adopts the lock the launcher passed via `GRU_MINION_LOCK_FD` (captured at startup), if any.
///
/// Returns `None` (caller falls back to a normal acquire) when the variable is
/// absent or does not validate as this minion's lockfile.
fn acquire_inherited_lock(minion_id: &str) -> Option<MinionLock> {
    #[cfg(unix)]
    {
        let fd = crate::minion_lock::captured_inherited_fd()?;
        match MinionLock::adopt_inherited(minion_id, fd) {
            Ok(lock) => Some(lock),
            Err(e) => {
                log::warn!("Ignoring inherited minion lock for {minion_id}: {e:#}");
                None
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = minion_id;
        None
    }
}

/// Worker entry point: runs phases 3-5 for a previously-registered minion.
///
/// Looks up the minion in the registry by ID, resolves the agent backend,
/// and runs the agent session, PR creation, and monitoring phases.
async fn run_worker(minion_id: &str, issue: &str, opts: FixOptions) -> Result<i32> {
    // Defence-in-depth against duplicate agent subprocesses (issue #865).
    // Held for the lifetime of this function; released on drop (normal exit,
    // panic, or SIGKILL via kernel fd close). The registry check in
    // `check_and_claim_session` is the primary barrier — this advisory lock
    // is a second layer so a registry bug (stale PID, mode mismatch) cannot
    // produce two live agents against the same minion.
    let inherited = acquire_inherited_lock(minion_id);
    let _minion_lock = match inherited.map_or_else(|| MinionLock::try_acquire(minion_id), Ok) {
        Ok(lock) => lock,
        Err(e) => {
            if e.downcast_ref::<SessionClaimError>().is_some() {
                log::error!(
                    "Minion {} already has a live owner (advisory lock held); refusing to start worker",
                    minion_id
                );
                return Ok(EXIT_ALREADY_RUNNING);
            }
            return Err(e);
        }
    };

    let FixOptions {
        timeout: timeout_opt,
        review_timeout: review_timeout_opt,
        monitor_timeout: monitor_timeout_opt,
        quiet,
        agent,
        no_watch,
        auto_merge,
        ..
    } = opts;

    // Parse review/monitor timeouts
    let review_timeout = review_timeout_opt
        .map(|s| parse_timeout(&s))
        .transpose()
        .context("Invalid --review-timeout value")?;

    let monitor_timeout = match monitor_timeout_opt {
        Some(s) => {
            let d = parse_timeout(&s).context("Invalid --monitor-timeout value")?;
            if d.is_zero() {
                anyhow::bail!("--monitor-timeout must be greater than zero");
            }
            d
        }
        None => Duration::from_secs(24 * 3600),
    };

    // Look up minion in registry
    let mid = minion_id.to_string();
    let registry_info = with_registry(move |reg| Ok(reg.get(&mid).cloned())).await?;

    let info =
        registry_info.with_context(|| format!("Minion {} not found in registry", minion_id))?;

    // Revalidate the checkout under the worker's lock: where lock handoff is
    // unsupported (non-Unix) the launcher's validation can be stale, and a
    // surviving metadata dir would otherwise be used as the checkout.
    if !info.has_resumable_dir() {
        if let Err(e) = crate::minion_registry::retire_unusable_minion(minion_id).await {
            log::warn!("Failed to retire Minion {minion_id}: {e:#}");
        }
        anyhow::bail!(
            "Minion {} has no usable checkout (probably removed by `gru clean`)",
            minion_id
        );
    }

    // Validate repo format
    if !info.repo.contains('/') {
        anyhow::bail!("Invalid repo format in registry: '{}'", info.repo);
    }

    let session_id =
        Uuid::parse_str(&info.session_id).context("Failed to parse session ID from registry")?;

    let checkout_path = info.checkout_path();
    let mut wt_ctx = WorktreeContext {
        minion_id: minion_id.to_string(),
        branch_name: info.branch.clone(),
        minion_dir: info.worktree.clone(),
        checkout_path,
        session_id,
        session_established: info.session_established,
    };

    // Resolve backend from the Minion's recorded identity, not `--agent`:
    // on a fresh start the registry was just written from `--agent`, and on
    // an auto-resume the recorded profile/backend must win so a Minion never
    // switches agents mid-flight (see `resolve_recorded_agent`).
    if let Some(requested) = agent.as_deref().filter(|a| *a != info.agent_display_name()) {
        log::debug!(
            "Worker for {} using recorded agent '{}' (requested '{}')",
            minion_id,
            info.agent_display_name(),
            requested
        );
    }
    // `handle_fix` already checked this before spawning the worker, so an
    // error here means the config changed in between.
    let backend =
        agent_registry::resolve_recorded_agent(&info.agent_name, info.agent_profile.as_deref())
            .with_context(|| format!("Minion {}: failed to resolve its recorded agent", minion_id))?
            .backend;

    // Fetch fresh issue details for the worker
    let host_registry = crate::config::load_host_registry();
    let issue_ctx = resolve_issue(issue, &host_registry).await?;

    // Determine resume phase from registry: the phase a failed run stopped in,
    // rewound to Setup if the backend never reported its session ID.
    let start_phase = worker::effective_start_phase(
        &*backend,
        &info.orchestration_phase,
        info.failed_phase.as_ref(),
        wt_ctx.session_established,
        info.pr.is_some(),
    );

    // Adopted PRs (`gru adopt`) skip implementation and PR creation.
    if info.command == ADOPT_COMMAND {
        return run_adopted_pipeline(
            &*backend,
            &issue_ctx,
            &mut wt_ctx,
            &start_phase,
            quiet,
            timeout_opt.as_deref(),
            review_timeout,
            monitor_timeout,
        )
        .await;
    }

    let unpushed = stopped_before_push(&*backend, &start_phase, &info, &issue_ctx.host).await;

    // Phase 3: Run agent
    let agent_result = match worker::run_agent_phase(
        &*backend,
        &issue_ctx,
        &mut wt_ctx,
        &start_phase,
        quiet,
        timeout_opt.as_deref(),
        worker::AgentPhasePrompts {
            command: &info.command,
            resume_prompt: None, // use default resume prompt
            stored_prompt: Some(&info.prompt),
            unpushed,
        },
    )
    .await
    {
        Ok(result) => result,
        Err(e) if is_stuck_or_timeout_error(&e) => return Ok(1),
        Err(e) => return Err(e),
    };

    // Check agent result — non-zero exit means failure
    if let Some(ref result) = agent_result {
        if result.quota.is_some() {
            // Paused on quota: release ownership so a later resume can claim
            // the Minion. The phase stays RunningAgent (see run_agent_phase).
            let mid = wt_ctx.minion_id.clone();
            let _ = with_registry(move |reg| {
                reg.update(&mid, |info| {
                    info.clear_pid();
                    info.mode = MinionMode::Stopped;
                })
            })
            .await;
            return Ok(EXIT_QUOTA_EXHAUSTED);
        }
        if result.question.is_some() {
            // Waiting for an answer: release ownership so a resume can claim
            // the Minion (the phase is already Waiting).
            let mid = wt_ctx.minion_id.clone();
            let _ = with_registry(move |reg| {
                reg.update(&mid, |info| {
                    info.clear_pid();
                    info.mode = MinionMode::Stopped;
                })
            })
            .await;
            return Ok(0);
        }
        if !result.status.success() {
            return Ok(crate::agent_runner::non_reserved_exit_code(
                result.status.code().unwrap_or(EXIT_CODE_SIGNAL_TERMINATED),
            ));
        }
    }

    // Phase 4: Create PR
    let pr_number =
        match worker::create_pr_phase(&issue_ctx, &wt_ctx, &start_phase, auto_merge).await {
            Ok(pr) => pr,
            Err(e) if pr::is_already_blocked(&e) => {
                log::error!("🚨 {:#}", e);
                // `handle_pr_creation` already commented on the issue and
                // applied `gru:blocked`. Skip the `gru:failed` cleanup so the
                // blocked label is not overwritten, but still clear the
                // PID/mode in the registry.
                let mid = wt_ctx.minion_id.clone();
                let _ = with_registry(move |reg| {
                    reg.update(&mid, |info| {
                        info.clear_pid();
                        info.mode = MinionMode::Stopped;
                    })
                })
                .await;
                return Ok(1);
            }
            Err(e) => {
                helpers::cleanup_post_agent_failure(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                    issue_ctx.issue_num,
                    &wt_ctx.minion_id,
                    &format!("{:#}", e),
                )
                .await;
                return Err(e);
            }
        };

    if no_watch {
        if let Some(ref pr_num) = pr_number {
            println!(
                "PR #{} created. Skipping lifecycle monitoring (--no-watch).",
                pr_num
            );
        }
        update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Completed).await;
        return Ok(worker::agent_exit_code(&agent_result));
    }

    // Phase 5: Monitor PR lifecycle
    let monitor_result = worker::monitor_pr_phase(
        &*backend,
        &issue_ctx,
        &wt_ctx,
        &pr_number,
        timeout_opt.as_deref(),
        review_timeout,
        monitor_timeout,
    )
    .await;

    if monitor_result.is_err() {
        // monitor_pr_phase already marks the issue as blocked on its known
        // failure paths; no label cleanup needed here.
        return Ok(1);
    }

    update_orchestration_phase(&wt_ctx.minion_id, OrchestrationPhase::Completed).await;

    // Clear PID from registry on clean exit
    let mid_cleanup = minion_id.to_string();
    let _ = with_registry(move |reg| {
        reg.update(&mid_cleanup, |info| {
            info.clear_pid();
            info.mode = MinionMode::Stopped;
        })
    })
    .await;

    Ok(worker::agent_exit_code(&agent_result))
}

/// User action from the `--discuss` interactive prompt.
enum DiscussAction {
    Proceed,
    Append(String),
    Abort,
}

/// Reads a line-based command: empty line (just Enter) to proceed, 'a' + Enter to
/// append context, or 'q' + Enter to abort. When 'a' is chosen, reads additional
/// lines until an empty line or EOF.
fn read_discuss_input() -> Result<DiscussAction> {
    use std::io::{BufRead, Write};

    let stdin = std::io::stdin();

    loop {
        print!("> ");
        std::io::stdout().flush()?;

        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        let trimmed = line.trim();

        match trimmed {
            "" => return Ok(DiscussAction::Proceed),
            "q" | "Q" => return Ok(DiscussAction::Abort),
            "a" | "A" => {
                println!("Enter extra context (empty line to finish):");
                let mut context_lines = Vec::new();
                loop {
                    let mut buf = String::new();
                    stdin.lock().read_line(&mut buf)?;
                    if buf.trim().is_empty() {
                        break;
                    }
                    context_lines.push(buf);
                }
                let text = context_lines.concat().trim_end().to_string();
                if text.is_empty() {
                    println!("No context entered. Proceeding with original prompt.\n");
                    return Ok(DiscussAction::Proceed);
                } else {
                    return Ok(DiscussAction::Append(text));
                }
            }
            other => {
                println!("Unknown input '{}'. Enter, 'a', or 'q'.", other);
            }
        }
    }
}

/// Handles the fix command by delegating to the agent backend.
/// Returns the exit code from the agent process.
///
/// In normal (foreground) mode, orchestrates:
/// 1. `resolve_issue` - Parse issue, check duplicates, fetch details
/// 2. `setup_worktree` - Clone repo, create worktree, register minion
/// 3. Spawn background worker process
/// 4. Auto-tail events.jsonl (unless --detach)
///
/// In worker mode (--worker <minion_id>), runs phases 3-5 directly:
/// 3. `run_agent_session` - Build prompt, run agent, track progress
/// 4. `handle_pr_creation` - Push check, create PR, update labels
/// 5. `monitor_pr_lifecycle` - Review, poll for updates, handle feedback
///
/// If a previous session for the same issue was interrupted, it will
/// automatically resume from the last completed phase.
pub(crate) async fn handle_fix(issue: &str, mut opts: FixOptions) -> Result<i32> {
    // Worker mode: run phases 3-5 directly (background process)
    if let Some(ref minion_id) = opts.worker {
        let mid = minion_id.clone();
        return run_worker(&mid, issue, opts).await;
    }

    // Fail fast on an unknown explicit `--agent`, before any GitHub calls.
    agent_registry::validate_explicit_agent(opts.agent.as_deref())?;

    let quiet = opts.quiet;
    let force_new = opts.force_new;
    let detach = opts.detach;
    let discuss = opts.discuss;

    // --discuss requires an interactive terminal
    if discuss {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            bail!("--discuss requires an interactive terminal (stdin is not a TTY)");
        }
    }

    let ignore_deps = opts.ignore_deps;

    // Phase 1: Resolve issue
    let host_registry = crate::config::load_host_registry();
    let issue_ctx = resolve_issue(issue, &host_registry).await?;

    // Precedence for new Minions: --agent > [repos."<spec>"] agent >
    // [github_hosts.<name>] agent > [agent] default. Resumed Minions keep
    // their recorded agent (below).
    // Config is only consulted when `--agent` wasn't given.
    let repo_target = (
        issue_ctx.host.as_str(),
        issue_ctx.owner.as_str(),
        issue_ctx.repo.as_str(),
    );
    let explicit_agent = opts.agent.is_some();
    let agent_name =
        agent_registry::agent_name_for_target(opts.agent.as_deref(), Some(repo_target));
    // The worker receives the resolved name via `--agent`.
    opts.agent = Some(agent_name.clone());
    let agent_name = &agent_name;
    // Stored on the Minion below, so the worker doesn't need the flag. The
    // config only applies to new Minions: one that is resumed keeps its setting
    // unless `--no-questions` was passed.
    let explicit_no_questions = opts.no_questions;
    opts.no_questions |= !crate::config::questions_enabled(repo_target);

    // Check for unresolved blockers (unless --ignore-deps)
    if !ignore_deps {
        let body = issue_ctx
            .details
            .as_ref()
            .map(|d| d.body.as_str())
            .unwrap_or("");
        if let Some(issue_num) = issue_ctx.issue_num {
            let blockers = crate::dependencies::get_blockers(
                &issue_ctx.host,
                &issue_ctx.owner,
                &issue_ctx.repo,
                issue_num,
                body,
            )
            .await;

            if !blockers.is_empty() {
                let blocker_list: Vec<String> =
                    blockers.iter().map(|n| format!("#{}", n)).collect();
                println!(
                    "⚠️  Issue #{} may have unresolved blockers: {}",
                    issue_num,
                    blocker_list.join(", ")
                );
                println!("   Use --ignore-deps to suppress this warning.");
            }
        }
    }

    // Rename tmux window early with the initial `gru:do:#N` name
    let tmux_guard = TmuxGuard::new(&format!(
        "gru:do:#{}",
        issue_ctx
            .issue_num
            .map_or("?".to_string(), |n| n.to_string())
    ));

    // Phase 2: Determine whether to resume or start fresh
    // Held from before worktree creation until the worker is spawned (issue #977).
    let launch_lock: Option<MinionLock>;
    let (wt_ctx, is_fresh) = if force_new {
        let agent = agent_registry::resolve_agent(agent_name)?;
        let (ctx, lock) = setup_worktree(&issue_ctx, &agent, &opts).await?;
        launch_lock = Some(lock);
        (ctx, true)
    } else {
        let mut contention_retries = 0u32;
        loop {
            break match check_existing_minions(
                &issue_ctx.owner,
                &issue_ctx.repo,
                issue_ctx.issue_num,
            )
            .await?
            {
                // The requested agent is resolved only for fresh starts: an
                // auto-resume uses the Minion's recorded agent, so an
                // unresolvable request (e.g. a deleted profile still named by
                // `[agent] default`) must not block it. Resolution still happens
                // before `setup_worktree`, i.e. before any side effects.
                ExistingMinionCheck::None => {
                    let agent = agent_registry::resolve_agent(agent_name)?;
                    let (ctx, lock) = setup_worktree(&issue_ctx, &agent, &opts).await?;
                    launch_lock = Some(lock);
                    (ctx, true)
                }
                ExistingMinionCheck::Resumable(minion_id, info) => {
                    // Take the minion lock before committing to the resume so
                    // `gru clean --force` can't remove the checkout between this
                    // decision and the worker's own acquire (issue #1031). Handed
                    // to the worker via the same fd handoff as fresh starts.
                    let lock = match MinionLock::try_acquire(&minion_id) {
                        Ok(lock) => lock,
                        Err(e) if e.downcast_ref::<SessionClaimError>().is_some() => {
                            // Someone took the lock after the check: a live owner
                            // or `gru clean`. Re-resolve candidates: a live owner
                            // then yields AlreadyRunning, and a cleanup that
                            // deleted the Minion yields a fresh start. Bounded so
                            // an unexpected holder can't spin us forever.
                            contention_retries += 1;
                            if contention_retries > MAX_RESUME_LOCK_RETRIES {
                                log::warn!(
                                "Minion {minion_id} stayed locked by another process; not resuming"
                            );
                                return Ok(EXIT_ALREADY_RUNNING);
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    // The registry snapshot predates the lock: a `gru clean` that
                    // finished in between leaves a stale entry. Treat that as
                    // non-resumable and start fresh instead of failing.
                    if let Some(reason) = resume_blocker(&minion_id).await? {
                        log::warn!(
                            "Minion {minion_id} is not resumable ({reason}); starting fresh"
                        );
                        println!(
                            "⚠️  Minion {minion_id} can't be resumed ({reason}); starting fresh"
                        );
                        // Retire the stale entry so it isn't selected again,
                        // then re-resolve candidates: another launcher may
                        // already have replaced it, or an older resumable
                        // session may exist. Only the `None` path starts fresh,
                        // so replacement selection stays on one code path.
                        crate::minion_registry::retire_unusable_minion(&minion_id)
                            .await
                            .with_context(|| {
                                format!(
                                    "Failed to retire non-resumable Minion {minion_id} ({reason})"
                                )
                            })?;
                        drop(lock);
                        contention_retries += 1;
                        if contention_retries > MAX_RESUME_LOCK_RETRIES {
                            anyhow::bail!(
                                "Gave up re-resolving after {MAX_RESUME_LOCK_RETRIES} attempts (lock contention or \
non-resumable Minions); last: {minion_id} is not resumable ({reason})"
                            );
                        }
                        continue;
                    } else {
                        launch_lock = Some(lock);
                        let phase = info.orchestration_phase.clone();
                        println!(
                            "🔄 Resuming interrupted session {} (phase: {:?})",
                            minion_id, phase
                        );
                        // The recorded agent always wins on resume (the worker
                        // re-resolves it from the registry); flag a mismatch so the
                        // user knows `--agent` / the config default was not applied.
                        if let Some(msg) =
                            resume_agent_mismatch_warning(&minion_id, &info, agent_name)
                        {
                            log::warn!("{}", msg);
                            // Only echo to the terminal when the requested agent isn't
                            // just the config default (e.g. `gru lab` forwarding its
                            // default), so routine resumes of non-default Minions
                            // aren't noisy.
                            if should_echo_resume_mismatch(explicit_agent, agent_name, || {
                                agent_registry::resolve_default_agent_name_for_repo(Some(
                                    repo_target,
                                ))
                            }) {
                                println!("⚠️  {}", msg);
                            }
                        }
                        // Check the recorded agent here, before spawning the worker.
                        // If the worker hit the error instead, it would exit early, the
                        // tail would end normally and `gru do` would exit 0. Failing
                        // here returns non-zero and leaves the Minion's phase as it
                        // was, so it can still be resumed once config.toml is fixed.
                        agent_registry::resolve_recorded_agent(
                            &info.agent_name,
                            info.agent_profile.as_deref(),
                        )
                        .with_context(|| {
                            format!(
                            "Cannot resume Minion {}: failed to resolve its recorded agent '{}'",
                            minion_id,
                            info.agent_display_name()
                        )
                        })?;
                        // As in `gru resume`: the time a Minion was started with
                        // keeps running while it waits for an answer.
                        let extended_deadline = opts
                            .timeout
                            .as_deref()
                            .map(deadline_after)
                            .transpose()
                            .context("Invalid --timeout value")?;
                        if opts.timeout.is_none() && info.has_open_question() {
                            if let Some(deadline) = info.timeout_deadline {
                                opts.timeout =
                                    Some(remaining_timeout(deadline).ok_or_else(|| {
                                        deadline_error(
                                            &minion_id,
                                            deadline,
                                            "Its question is still open.",
                                        )
                                    })?);
                            }
                        }
                        // Count this auto-resume (refunded if it stops on quota) and
                        // drop the pause from the previous run. Otherwise a worker
                        // that fails before its agent phase clears it would leave
                        // RunningAgent + a pause behind, and `worker_outcome` would
                        // report an ordinary failure as a quota pause (exit 4).
                        let mid = minion_id.clone();
                        with_registry(move |reg| {
                            reg.update(&mid, |info| {
                                info.record_resume_attempt();
                                info.quota_paused_until = None;
                                info.no_questions |= explicit_no_questions;
                                info.timeout_deadline =
                                    extend_deadline(info.timeout_deadline, extended_deadline);
                                if extended_deadline.is_some() {
                                    info.retry_pr_answer();
                                }
                            })
                        })
                        .await
                        .ok();
                        let session_id = Uuid::parse_str(&info.session_id)
                            .context("Failed to parse session ID from registry")?;
                        let checkout_path = info.checkout_path();
                        (
                            WorktreeContext {
                                minion_id,
                                branch_name: info.branch,
                                minion_dir: info.worktree,
                                checkout_path,
                                session_id,
                                session_established: info.session_established,
                            },
                            false,
                        )
                    }
                }
                ExistingMinionCheck::AlreadyRunning => return Ok(EXIT_ALREADY_RUNNING),
            };
        }
    };

    // Update tmux window name now that we have the Minion ID (gru:do:#N → gru:M042:#N)
    tmux_guard.rename(&format!(
        "gru:{}:#{}",
        wt_ctx.minion_id,
        issue_ctx
            .issue_num
            .map_or("?".to_string(), |n| n.to_string())
    ));

    // Claim the issue on fresh starts (skip on resume — already claimed)
    if is_fresh {
        claim_issue(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            issue_ctx.issue_num,
        )
        .await;
    }

    // --discuss: show prompt and wait for user input before launching.
    // Uses build_full_prompt so the user sees exactly what the agent will receive.
    // Loops after append so the user can verify the final prompt before proceeding.
    if discuss {
        let questions_left = question::load_info(&wt_ctx.minion_id)
            .await?
            .questions_left();
        loop {
            let prompt = agent::build_full_prompt(&issue_ctx, &wt_ctx, questions_left);
            println!("\n--- Assembled Prompt ---");
            println!("{}", prompt);
            println!("--- End Prompt ---\n");
            println!("Press Enter to launch, or:");
            println!("  a  - append extra context");
            println!("  q  - abort (worktree preserved)\n");

            match read_discuss_input()? {
                DiscussAction::Proceed => break,
                DiscussAction::Append(text) => {
                    let extra_path = wt_ctx.minion_dir.join(agent::EXTRA_CONTEXT_FILENAME);
                    std::fs::write(&extra_path, &text)
                        .with_context(|| format!("Failed to write {}", extra_path.display()))?;
                    println!("Extra context saved. Rebuilding prompt...\n");
                    continue;
                }
                DiscussAction::Abort => {
                    // Only unclaim on fresh starts — resumed minions were already claimed
                    // by a previous session, and unclaiming would incorrectly release that claim.
                    if is_fresh {
                        if let Some(issue_num) = issue_ctx.issue_num {
                            helpers::try_unclaim_issue(
                                &issue_ctx.host,
                                &issue_ctx.owner,
                                &issue_ctx.repo,
                                issue_num,
                            )
                            .await;
                        }
                    }
                    println!(
                        "Aborted. Worktree preserved at: {}",
                        wt_ctx.checkout_path.display()
                    );
                    return Ok(0);
                }
            }
        }
    }

    // To tell a new question from one that was asked before this run.
    let asked_before = question::load_info(&wt_ctx.minion_id)
        .await?
        .questions_asked;

    // Phase 3: Spawn background worker
    let worker = spawn_worker(
        issue,
        &wt_ctx.minion_id,
        &wt_ctx.minion_dir,
        &opts,
        launch_lock,
    )
    .await?;

    println!(
        "Minion {} spawned for issue #{} (PID: {})",
        wt_ctx.minion_id,
        issue_ctx
            .issue_num
            .map_or("?".to_string(), |n| n.to_string()),
        worker.pid
    );

    if detach {
        println!(
            "Detached. Use `gru logs {}` to follow progress, `gru stop {}` to cancel.",
            wt_ctx.minion_id, wt_ctx.minion_id
        );
        return Ok(0);
    }

    // Auto-tail events
    println!(
        "Streaming progress... (Ctrl+C to detach, `gru stop {}` to cancel)\n",
        wt_ctx.minion_id
    );

    let events_path = wt_ctx.minion_dir.join("events.jsonl");
    let issue_str = issue_ctx
        .issue_num
        .map_or("?".to_string(), |n| n.to_string());
    // Watch the worker PID we spawned; the registry's `info.pid` may be
    // overwritten with the agent PID once the worker starts the agent.
    let tail_end = crate::log_viewer::tail_events(
        events_path,
        &wt_ctx.minion_id,
        &issue_str,
        quiet,
        Some(worker),
    )
    .await?;
    if matches!(tail_end, crate::log_viewer::TailEnd::Detached) {
        return Ok(0);
    }

    // Report a recorded worker failure without leaking the backend's exit
    // code into the Lab's reserved gru do exit codes.
    let minion_id = wt_ctx.minion_id;
    let lookup_id = minion_id.clone();
    let outcome = with_registry(move |registry| {
        Ok(registry
            .get(&lookup_id)
            .map(|info| worker_outcome(info, asked_before)))
    })
    .await?
    .unwrap_or(WorkerOutcome::Done);
    match outcome {
        WorkerOutcome::Done => Ok(0),
        WorkerOutcome::Failed => Ok(1),
        WorkerOutcome::StillWaiting => {
            println!(
                "❌ Minion {minion_id} couldn't continue; see {}. It is still \
                 waiting; try again with `gru resume {minion_id}`.",
                wt_ctx.minion_dir.join("gru.log").display()
            );
            Ok(1)
        }
        WorkerOutcome::Waiting => {
            println!(
                "❓ Minion {minion_id} asked a question on issue #{issue_str} and is waiting for \
                 an answer. Answer it there; the Lab then continues the Minion. Without the Lab, \
                 run `gru resume {minion_id}`."
            );
            Ok(0)
        }
        WorkerOutcome::QuotaPaused(until) => {
            println!(
                "⏸️  Minion {} paused until {}: the agent's usage quota is exhausted. \
                 The issue was not marked failed; run `gru resume {}` after the reset.",
                minion_id,
                crate::agent_quota::format_until(until),
                minion_id
            );
            Ok(EXIT_QUOTA_EXHAUSTED)
        }
    }
}

/// How a `gru do` worker ended, as recorded in the registry.
#[derive(Debug, PartialEq)]
enum WorkerOutcome {
    Done,
    Failed,
    /// The agent asked a question; resumable once it is answered.
    Waiting,
    /// The run failed, leaving the Minion waiting on a question it asked
    /// earlier.
    StillWaiting,
    /// Agent stopped on an exhausted quota; resumable after the given time.
    QuotaPaused(chrono::DateTime<Utc>),
}

/// `asked_before` is the Minion's `questions_asked` from before the run.
fn worker_outcome(info: &crate::minion_registry::MinionInfo, asked_before: u32) -> WorkerOutcome {
    match (&info.orchestration_phase, info.quota_paused_until) {
        (OrchestrationPhase::Failed, _) => WorkerOutcome::Failed,
        (OrchestrationPhase::Waiting, _) if info.questions_asked > asked_before => {
            WorkerOutcome::Waiting
        }
        (OrchestrationPhase::Waiting, _) => WorkerOutcome::StillWaiting,
        // Phase is RunningAgent while paused; any later phase means the
        // agent got past the pause and the field is stale.
        (OrchestrationPhase::RunningAgent, Some(until)) => WorkerOutcome::QuotaPaused(until),
        _ => WorkerOutcome::Done,
    }
}

/// Whether to echo a resume agent mismatch to the terminal: only when the
/// requested agent was passed explicitly and differs from the repo's
/// configured default (`gru lab` always forwards the repo default via
/// `--agent`, so routine Lab resumes of non-default Minions stay quiet).
/// `repo_default` is only called for explicit requests.
fn should_echo_resume_mismatch(
    explicit: bool,
    requested: &str,
    repo_default: impl FnOnce() -> String,
) -> bool {
    explicit && requested != repo_default()
}

/// Returns a warning when `gru do` auto-resumes a Minion recorded with a
/// different agent than the one requested (via `--agent` or the config
/// default). The recorded agent is used regardless; `--force-new` starts a
/// fresh Minion with the requested agent instead.
fn resume_agent_mismatch_warning(
    minion_id: &str,
    info: &crate::minion_registry::MinionInfo,
    requested: &str,
) -> Option<String> {
    let recorded = info.agent_display_name();
    if recorded == requested {
        return None;
    }
    Some(format!(
        "Minion {} was started with agent '{}'; resuming with it instead of '{}'. \
         Use --force-new to start a fresh Minion with '{}'.",
        minion_id, recorded, requested, requested
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runner::AgentRunnerError;
    use types::IssueDetails;

    #[test]
    fn test_worker_outcome() {
        let until = Utc::now() + chrono::Duration::hours(1);
        let outcome = |phase, quota_paused_until| {
            let info = crate::minion_registry::MinionInfo {
                orchestration_phase: phase,
                quota_paused_until,
                questions_asked: 1,
                ..crate::minion_registry::test_support::minion_info()
            };
            (worker_outcome(&info, 0), worker_outcome(&info, 1))
        };
        // The question was asked in this run, or in an earlier one.
        assert_eq!(
            outcome(OrchestrationPhase::Waiting, None),
            (WorkerOutcome::Waiting, WorkerOutcome::StillWaiting)
        );
        for (phase, quota, expected) in [
            (
                OrchestrationPhase::RunningAgent,
                Some(until),
                WorkerOutcome::QuotaPaused(until),
            ),
            (
                OrchestrationPhase::Failed,
                Some(until),
                WorkerOutcome::Failed,
            ),
            (OrchestrationPhase::Failed, None, WorkerOutcome::Failed),
            (
                OrchestrationPhase::MonitoringPr,
                Some(until),
                WorkerOutcome::Done,
            ),
            (OrchestrationPhase::Completed, None, WorkerOutcome::Done),
        ] {
            assert_eq!(outcome(phase, quota).1, expected);
        }
    }

    #[test]
    fn test_should_echo_resume_mismatch() {
        // Implicit (config-resolved) requests never echo and never re-read config.
        assert!(!should_echo_resume_mismatch(
            false,
            "codex",
            || unreachable!()
        ));
        // Explicit request equal to the repo default (e.g. forwarded by gru lab).
        assert!(!should_echo_resume_mismatch(true, "agy-high", || {
            "agy-high".into()
        }));
        // Explicit request that differs from the repo default.
        assert!(should_echo_resume_mismatch(true, "codex", || "agy-high".into()));
    }

    #[test]
    fn test_resume_agent_mismatch_warning() {
        let recorded = crate::minion_registry::MinionInfo {
            agent_name: "antigravity".to_string(),
            agent_profile: Some("agy-high".to_string()),
            ..crate::minion_registry::test_support::minion_info()
        };
        // Same profile requested: no warning.
        assert!(resume_agent_mismatch_warning("M001", &recorded, "agy-high").is_none());
        // Backend name alone differs from the recorded profile.
        let msg = resume_agent_mismatch_warning("M001", &recorded, "antigravity").unwrap();
        assert!(msg.contains("'agy-high'"), "{msg}");
        assert!(msg.contains("--force-new"), "{msg}");

        let plain = crate::minion_registry::test_support::minion_info();
        assert!(resume_agent_mismatch_warning("M002", &plain, "claude").is_none());
        let msg = resume_agent_mismatch_warning("M002", &plain, "claude-sonnet").unwrap();
        assert!(
            msg.contains("resuming with it instead of 'claude-sonnet'"),
            "{msg}"
        );
    }

    /// Creates a test `WorktreeContext` with separate minion_dir and checkout_path.
    fn test_wt_ctx(path: &std::path::Path) -> WorktreeContext {
        let checkout = path.join("checkout");
        // Create checkout dir with .git marker so resolve_checkout_path detects new layout
        let _ = std::fs::create_dir_all(&checkout);
        let _ = std::fs::write(checkout.join(".git"), "gitdir: test");
        WorktreeContext {
            minion_id: "M001".to_string(),
            branch_name: "minion/issue-42-M001".to_string(),
            minion_dir: path.to_path_buf(),
            checkout_path: checkout,
            session_id: Uuid::new_v4(),
            session_established: None,
        }
    }

    #[test]
    fn test_build_fix_prompt_with_details() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: Some(IssueDetails {
                title: "Fix the widget".to_string(),
                body: "The widget is broken".to_string(),
                labels: vec!["bug".to_string(), "priority:high".to_string()],
            }),
        };

        let prompt = agent::build_fix_prompt(&ctx, &wt_ctx, 0);
        assert!(prompt.starts_with("# Issue #42: Fix the widget"));
        assert!(prompt.contains("octocat/hello-world/issues/42"));
        assert!(prompt.contains("The widget is broken"));
        assert!(prompt.contains("Labels: bug, priority:high"));
        assert!(prompt.contains("## 1. Check if Decomposition is Needed"));
    }

    #[test]
    fn test_build_fix_prompt_without_details() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: None,
        };

        let prompt = agent::build_fix_prompt(&ctx, &wt_ctx, 0);
        assert_eq!(prompt, "/do 42");
    }

    #[test]
    fn test_build_fix_prompt_empty_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(7),
            details: Some(IssueDetails {
                title: "Add feature".to_string(),
                body: "Please add this feature".to_string(),
                labels: vec![],
            }),
        };

        let prompt = agent::build_fix_prompt(&ctx, &wt_ctx, 0);
        assert!(prompt.contains("# Issue #7: Add feature"));
        assert!(!prompt.contains("Labels:"));
    }

    #[test]
    fn test_build_fix_prompt_uses_template_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "myorg".to_string(),
            repo: "myproject".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(99),
            details: Some(IssueDetails {
                title: "Template test".to_string(),
                body: "Body content here".to_string(),
                labels: vec!["enhancement".to_string()],
            }),
        };

        let prompt = agent::build_fix_prompt(&ctx, &wt_ctx, 0);

        // Verify template variables were substituted (no {{ }} patterns remaining
        // for known variables)
        assert!(!prompt.contains("{{ issue_number }}"));
        assert!(!prompt.contains("{{ issue_title }}"));
        assert!(!prompt.contains("{{ issue_body }}"));
        assert!(!prompt.contains("{{ repo_owner }}"));
        assert!(!prompt.contains("{{ repo_name }}"));

        // Verify the substituted values are present
        assert!(prompt.contains("99"));
        assert!(prompt.contains("Template test"));
        assert!(prompt.contains("Body content here"));
        assert!(prompt.contains("myorg"));
        assert!(prompt.contains("myproject"));
        assert!(prompt.contains("Labels: enhancement"));
    }

    #[test]
    fn test_build_fix_prompt_repo_override() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        // Create a custom do prompt in the checkout dir (where the repo lives)
        let prompts_dir = wt_ctx.checkout_path.join(".gru").join("prompts");
        std::fs::create_dir_all(&prompts_dir).unwrap();

        std::fs::write(
            prompts_dir.join("do.md"),
            r#"---
description: Custom do
requires: [issue]
---
CUSTOM: Fix #{{ issue_number }} - {{ issue_title }}"#,
        )
        .unwrap();

        let ctx = IssueContext {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(55),
            details: Some(IssueDetails {
                title: "Custom test".to_string(),
                body: "Custom body".to_string(),
                labels: vec![],
            }),
        };

        let prompt = agent::build_fix_prompt(&ctx, &wt_ctx, 0);
        assert_eq!(prompt, "CUSTOM: Fix #55 - Custom test");
    }

    #[test]
    fn test_is_stuck_or_timeout_error_stuck() {
        let err: anyhow::Error = AgentRunnerError::InactivityStuck {
            minutes: 20,
            context: crate::silence_watchdog::SilenceContext {
                phase: crate::silence_watchdog::Phase::RunningTool,
                activity: crate::silence_watchdog::TreeActivity::LastActive { seconds: 4 },
            },
        }
        .into();
        assert!(is_stuck_or_timeout_error(&err));
    }

    #[test]
    fn test_is_stuck_or_timeout_error_task_timeout() {
        let err: anyhow::Error =
            AgentRunnerError::MaxTimeout(tokio::time::Duration::from_secs(600)).into();
        assert!(is_stuck_or_timeout_error(&err));
    }

    #[test]
    fn test_is_stuck_or_timeout_error_stream_timeout() {
        let err: anyhow::Error = AgentRunnerError::StreamTimeout {
            seconds: 300,
            context: crate::silence_watchdog::SilenceContext {
                phase: crate::silence_watchdog::Phase::RunningTool,
                activity: crate::silence_watchdog::TreeActivity::Idle,
            },
        }
        .into();
        assert!(is_stuck_or_timeout_error(&err));
    }

    #[test]
    fn test_is_stuck_or_timeout_error_other_error() {
        let err = anyhow::anyhow!("Failed to spawn claude process");
        assert!(!is_stuck_or_timeout_error(&err));
    }

    #[test]
    fn test_is_stuck_or_timeout_error_wrapped_in_context() {
        // Typed errors survive context wrapping, unlike string matching
        let err: anyhow::Error = AgentRunnerError::InactivityStuck {
            minutes: 20,
            context: crate::silence_watchdog::SilenceContext {
                phase: crate::silence_watchdog::Phase::RunningTool,
                activity: crate::silence_watchdog::TreeActivity::LastActive { seconds: 4 },
            },
        }
        .into();
        let wrapped = err.context("Claude session failed");
        assert!(is_stuck_or_timeout_error(&wrapped));
    }

    #[test]
    fn test_extra_context_appended_to_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: Some(IssueDetails {
                title: "Fix the widget".to_string(),
                body: "The widget is broken".to_string(),
                labels: vec!["bug".to_string()],
            }),
        };

        // Write extra_context.txt to minion_dir (simulates --discuss append)
        let extra_path = wt_ctx.minion_dir.join(agent::EXTRA_CONTEXT_FILENAME);
        std::fs::write(&extra_path, "use the new API, not the deprecated one").unwrap();

        let prompt = agent::build_full_prompt(&ctx, &wt_ctx, 0);
        assert!(prompt.contains("## Additional Context from User"));
        assert!(prompt.contains("use the new API, not the deprecated one"));
        // Base prompt should still be present
        assert!(prompt.contains("# Issue #42: Fix the widget"));
    }

    #[test]
    fn test_extra_context_empty_file_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: Some(IssueDetails {
                title: "Fix the widget".to_string(),
                body: "The widget is broken".to_string(),
                labels: vec![],
            }),
        };

        // Write empty extra_context.txt — should not appear in prompt
        let extra_path = wt_ctx.minion_dir.join(agent::EXTRA_CONTEXT_FILENAME);
        std::fs::write(&extra_path, "   \n  ").unwrap();

        let prompt = agent::build_full_prompt(&ctx, &wt_ctx, 0);
        assert!(!prompt.contains("## Additional Context from User"));
    }

    #[test]
    fn test_no_extra_context_file_produces_normal_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_ctx = test_wt_ctx(tmp.path());

        let ctx = IssueContext {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: Some(IssueDetails {
                title: "Fix the widget".to_string(),
                body: "The widget is broken".to_string(),
                labels: vec![],
            }),
        };

        // No extra_context.txt — normal case without --discuss
        let prompt = agent::build_full_prompt(&ctx, &wt_ctx, 0);
        assert!(!prompt.contains("## Additional Context from User"));
        assert!(prompt.contains("# Issue #42: Fix the widget"));
    }
}
