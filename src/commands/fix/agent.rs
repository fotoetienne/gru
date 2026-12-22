use super::helpers::try_post_progress_comment;
use super::types::{AgentResult, IssueContext, WorktreeContext};
use crate::agent::{AgentBackend, AgentEvent};
use crate::agent_runner::{
    run_agent_with_stream_monitoring, session_id_persister, SessionIdCallback,
    EXIT_CODE_SIGNAL_TERMINATED,
};
use crate::minion_registry::{
    get_process_start_time, is_session_established, with_registry, MinionMode, MinionRegistry,
};
use crate::progress::{ProgressConfig, ProgressDisplay};
use crate::progress_comments::{MinionPhase, ProgressCommentTracker};
use crate::prompt_loader;
use crate::prompt_renderer::{render_template, PromptContext};
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::process::Command as TokioCommand;
use uuid::Uuid;

/// Filename for extra context appended via `--discuss`.
/// Written by `handle_fix` on user input, read by `run_agent_session` at launch.
pub(crate) const EXTRA_CONTEXT_FILENAME: &str = "extra_context.txt";

/// Builds the prompt string from issue context using the prompt template system.
///
/// Loads the "do" prompt template (built-in or overridden via `.gru/prompts/do.md`
/// or legacy `.gru/prompts/fix.md`), builds a `PromptContext` from the issue
/// details, and renders the template.
/// Falls back to `/do <issue_num>` when issue details are unavailable.
///
/// `questions_left` is how many questions the Minion may ask on the issue.
pub(super) fn build_fix_prompt(
    ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    questions_left: u32,
) -> String {
    let Some(ref details) = ctx.details else {
        return format!(
            "/do {}",
            ctx.issue_num.map_or("?".to_string(), |n| n.to_string())
        );
    };

    // Try to load the prompt through the template system (allows overrides).
    // Use the worktree path as the repo root so `.gru/prompts/do.md` is found.
    let prompt_template = match prompt_loader::resolve_prompt("do", Some(&wt_ctx.checkout_path)) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("Failed to load do prompt: {e}, using /do fallback");
            None
        }
    };

    let template_content = match prompt_template {
        Some(ref p) => &p.content,
        None => {
            log::warn!("No 'do' prompt found (built-in or override), using /do fallback");
            return format!(
                "/do {}",
                ctx.issue_num.map_or("?".to_string(), |n| n.to_string())
            );
        }
    };

    // Build the context for rendering
    let labels_value = if details.labels.is_empty() {
        String::new()
    } else {
        format!("Labels: {}", details.labels.join(", "))
    };

    let mut prompt_ctx = PromptContext::new();
    prompt_ctx.issue_number = ctx.issue_num;
    prompt_ctx.issue_title = Some(details.title.clone());
    prompt_ctx.issue_body = Some(details.body.clone());
    prompt_ctx.repo_owner = Some(ctx.owner.clone());
    prompt_ctx.repo_name = Some(ctx.repo.clone());
    prompt_ctx.worktree_path = Some(wt_ctx.checkout_path.clone());
    prompt_ctx.minion_dir = Some(wt_ctx.minion_dir.clone());
    prompt_ctx.branch_name = Some(wt_ctx.branch_name.clone());
    prompt_ctx.minion_id = Some(wt_ctx.minion_id.clone());

    let mut variables = prompt_ctx.to_variables();
    // Add the labels variable (fix-specific, not in the standard PromptContext).
    // Value is "Labels: x, y" when present or empty string when none.
    // The template places {{ labels }} on its own line to handle both cases.
    variables.insert("labels".to_string(), labels_value);
    variables.insert(
        "question_instructions".to_string(),
        super::question::prompt_section(questions_left),
    );

    render_template(template_content, &variables)
}

/// Builds the full prompt including any extra context from `--discuss`.
///
/// Calls `build_fix_prompt` for the base prompt, then appends the contents
/// of `extra_context.txt` in the minion directory if present and non-empty.
pub(super) fn build_full_prompt(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    questions_left: u32,
) -> String {
    let mut prompt = build_fix_prompt(issue_ctx, wt_ctx, questions_left);

    let extra_path = wt_ctx.minion_dir.join(EXTRA_CONTEXT_FILENAME);
    match std::fs::read_to_string(&extra_path) {
        Ok(extra) => {
            if !extra.trim().is_empty() {
                prompt.push_str("\n\n## Additional Context from User\n\n");
                prompt.push_str(extra.trim());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Normal case: no extra context file (--discuss was not used)
        }
        Err(e) => {
            log::warn!(
                "⚠️  Failed to read extra context from {}: {}",
                extra_path.display(),
                e
            );
        }
    }

    prompt
}

/// Filename of the rendered prompt written by `gru prompt` into the minion
/// directory (see `commands::prompt::render_and_save_prompt`).
pub(crate) const PROMPT_FILENAME: &str = "prompt.txt";

/// Builds the prompt for a fresh (non-resume) agent start.
///
/// Used both for first runs and for retrying a minion whose earlier session
/// was never established (see `minion_registry::is_session_established`),
/// where there is no conversation to resume and the original task must be
/// re-sent:
///
/// - `"prompt"` minions reload the rendered prompt from `prompt.txt` in the
///   minion directory, falling back to `stored_prompt` (the registry's
///   truncated copy) if the file is missing or unreadable.
/// - Everything else (`"do"` / `"fix"`) renders the issue prompt via
///   [`build_full_prompt`].
///
/// `resume_prompt` (e.g. `gru resume --prompt` instructions) is appended so
/// it isn't silently dropped when a resume falls back to a fresh start.
pub(crate) fn build_fresh_start_prompt(
    command: &str,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    stored_prompt: Option<&str>,
    resume_prompt: Option<&str>,
    questions_left: u32,
) -> String {
    let mut prompt = if command == "prompt" {
        let path = wt_ctx.minion_dir.join(PROMPT_FILENAME);
        match std::fs::read_to_string(&path) {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "⚠️  Failed to read {} ({}); falling back to the registry's stored prompt",
                    path.display(),
                    e
                );
                stored_prompt.unwrap_or_default().to_string()
            }
        }
    } else {
        build_full_prompt(issue_ctx, wt_ctx, questions_left)
    };

    if let Some(extra) = resume_prompt.map(str::trim).filter(|p| !p.is_empty()) {
        prompt.push_str("\n\n## Additional Instructions\n\n");
        prompt.push_str(extra);
    }
    prompt
}

/// Default prompt for resuming a `command` Minion's agent session. Only
/// implementation commands are told to commit and push: a review must not
/// change the author's branch, and an ad-hoc prompt has its own instructions.
pub(crate) fn continuation_prompt(command: &str, issue_num: Option<u64>) -> String {
    match command {
        "review" => "Continue the PR review you were working on. Pick up where you left off. \
                     Review only: don't change, commit or push any code. If you already \
                     submitted the review, don't submit another one."
            .to_string(),
        "prompt" => "Continue the task you were given. Pick up where you left off.".to_string(),
        _ => format!(
            "Continue working on issue #{}. Pick up where you left off. \
             Review any uncommitted changes in the worktree and commit the ones that belong \
             to this work. Leave alone any that you didn't make or aren't sure about. \
             If you've already completed the implementation, proceed to push and write PR_DESCRIPTION.md.",
            issue_num.map_or("?".to_string(), |n| n.to_string())
        ),
    }
}

/// Runs a fresh agent session with stream monitoring and progress tracking.
///
/// Spawns the agent CLI with `prompt`, tracks progress, records PID in
/// registry, and cleans up on exit (success or failure).
pub(super) async fn run_agent_session(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    prompt: &str,
    quiet: bool,
    timeout_opt: Option<&str>,
) -> Result<AgentResult> {
    println!("🤖 Launching {}...\n", backend.name());

    let mut cmd = backend.build_command(
        &wt_ctx.checkout_path,
        &wt_ctx.session_id,
        prompt,
        &issue_ctx.host,
    );
    cmd.env("GRU_WORKSPACE", &wt_ctx.minion_id);
    run_agent_session_inner(backend, issue_ctx, wt_ctx, cmd, quiet, timeout_opt).await
}

/// Starts a new agent session with an explicit prompt (instead of the `do`
/// prompt). Used by `gru adopt` for its orientation session.
pub(super) async fn run_agent_session_with_prompt(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    prompt: &str,
    quiet: bool,
    timeout_opt: Option<&str>,
) -> Result<AgentResult> {
    println!("🤖 Launching {}...\n", backend.name());
    let mut cmd = backend.build_command(
        &wt_ctx.checkout_path,
        &wt_ctx.session_id,
        prompt,
        &issue_ctx.host,
    );
    cmd.env("GRU_WORKSPACE", &wt_ctx.minion_id);
    run_agent_session_inner(backend, issue_ctx, wt_ctx, cmd, quiet, timeout_opt).await
}

/// Runs a resumed agent session, continuing from a previous interrupted session.
///
/// Uses the backend's resume command to continue the existing conversation.
/// If `resume_prompt` is provided, it is used instead of the default continuation prompt.
pub(super) async fn resume_agent_session(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    quiet: bool,
    timeout_opt: Option<&str>,
    prompt: &str,
) -> Result<AgentResult> {
    println!("🔄 Resuming {} session...\n", backend.name());
    let mut cmd = backend
        .build_resume_command(
            &wt_ctx.checkout_path,
            &wt_ctx.session_id,
            prompt,
            &issue_ctx.host,
        )
        .context("Agent backend does not support resume")?;
    cmd.env("GRU_WORKSPACE", &wt_ctx.minion_id);
    run_agent_session_inner(backend, issue_ctx, wt_ctx, cmd, quiet, timeout_opt).await
}

/// Error context of a run whose agent process never started, so it can't have
/// received its prompt.
#[derive(Debug)]
pub(super) struct AgentNotStarted;

impl std::fmt::Display for AgentNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The agent didn't start")
    }
}

/// Shared implementation for running an agent session (new or resumed).
///
/// Handles stream monitoring, progress tracking, PID registration, and cleanup.
async fn run_agent_session_inner(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    cmd: TokioCommand,
    quiet: bool,
    timeout_opt: Option<&str>,
) -> Result<AgentResult> {
    let config = ProgressConfig {
        minion_id: wt_ctx.minion_id.clone(),
        issue: issue_ctx
            .issue_num
            .map_or("?".to_string(), |n| n.to_string()),
        quiet,
    };
    let progress = ProgressDisplay::new(config);

    let mut progress_tracker = ProgressCommentTracker::new(wt_ctx.minion_id.clone());

    struct CallbackState<'a> {
        progress: &'a ProgressDisplay,
        progress_tracker: &'a mut ProgressCommentTracker,
    }

    let callback_state = CallbackState {
        progress: &progress,
        progress_tracker: &mut progress_tracker,
    };

    let callback = |event: &AgentEvent| {
        // Detect phase transitions from structured tool-use events rather than
        // raw text, avoiding false positives on code snippets or file names.
        let previous_phase = callback_state.progress_tracker.current_phase();
        if let AgentEvent::ToolUse {
            ref tool_name,
            ref input_summary,
            ..
        } = event
        {
            if let Some(next_phase) =
                detect_phase_transition(tool_name, input_summary.as_deref(), previous_phase)
            {
                callback_state.progress_tracker.set_phase(next_phase);
            }
        }

        callback_state.progress.handle_event(event);
    };

    let spawned = Arc::new(AtomicBool::new(false));
    let on_spawn = {
        let spawned = spawned.clone();
        let record_pid =
            MinionRegistry::pid_callback(wt_ctx.minion_id.clone(), Some(MinionMode::Autonomous));
        Box::new(move |pid| {
            spawned.store(true, Ordering::Relaxed);
            record_pid(pid);
        })
    };

    // Persist a backend-assigned session ID as soon as the CLI reports it, for
    // both fresh and resumed runs (a resumed conversation that was pruned may
    // come back with a replacement ID).
    let on_session_id = session_id_persister(wt_ctx.minion_id.clone());

    // `events.jsonl` may already hold earlier runs, with their own questions.
    let events_start = super::question::events_end(&wt_ctx.minion_dir).await;

    let run_result = run_agent_with_stream_monitoring(
        cmd,
        backend,
        &wt_ctx.minion_dir,
        timeout_opt,
        Some(callback),
        Some(on_spawn),
        Some(on_session_id),
    )
    .await
    .map_err(|e| {
        if spawned.load(Ordering::Relaxed) {
            e
        } else {
            e.context(AgentNotStarted)
        }
    });

    // The agent child process has exited, but the parent worker process
    // continues into PR creation and monitoring. Transfer ownership back to
    // the current (parent) process PID and keep mode=Autonomous so that
    // concurrent `gru resume`/`gru attach` attempts are rejected by
    // `check_and_claim_session` (see issue #862: without this, the registry
    // reports the minion as Stopped while the worker is still alive, and a
    // second process can claim it and spawn a duplicate agent against the
    // same session, producing duplicate review replies).
    //
    // The ownership transfer is routed through `check_and_claim_session` so
    // the mode flip and the new PID are written in the same file-locked save.
    // A prior implementation wrote pid/mode as one registry.update and the
    // stale-pid check in `session_claim` happened in a separate lock window,
    // leaving a microsecond-wide TOCTOU window where a concurrent claimer
    // could observe `mode=Autonomous, pid=<dead child>` and reset + claim the
    // minion (issue #864).
    //
    // Token usage is persisted regardless of exit status (Ok with non-zero
    // exit) because cost data is valuable even for failed tasks. Only
    // stream-level errors (timeout, stuck) result in Err, in which case
    // partial usage is not saved. Token-usage is written in a separate
    // registry update because it is not part of the concurrency invariant;
    // serializing it with the atomic claim would entangle a presentation
    // concern with the lock-ordering guarantee.
    let token_usage = run_result.as_ref().ok().map(|r| r.token_usage.clone());
    // `run_agent_session_inner` is only invoked from within a worker process
    // (via `run_agent_phase` in worker.rs / resume.rs), so `process::id()`
    // here is always the worker PID — the process that owns the minion for
    // PR creation and monitoring after the agent child exits.
    let parent_pid = std::process::id();
    let parent_start_time = get_process_start_time(parent_pid);

    // Call with graceful=false so that transient registry IO/lock failures
    // propagate as Err rather than being silently swallowed into Ok(None) —
    // a silent failure here would leave the registry pointing at the dead
    // child PID, which is the exact state #864 aims to eliminate. We then
    // locally downgrade both error shapes to warn+continue so neither kills
    // the worker (which still has a valid agent_run to return) but both
    // remain visible in operator logs.
    let claim_result = crate::session_claim::check_and_claim_session(
        &wt_ctx.minion_id,
        MinionMode::Autonomous,
        Some((parent_pid, parent_start_time)),
        false,
    )
    .await;

    match claim_result {
        Ok(_) => {}
        Err(e)
            if e.downcast_ref::<crate::session_claim::SessionClaimError>()
                .is_some() =>
        {
            // A concurrent `gru resume`/`gru attach` won the race and now
            // owns the minion. The worker cannot safely re-stamp ownership,
            // but killing it would lose the work already done. Log loudly so
            // operators can correlate duplicate-agent incidents with this
            // event, and proceed — the other process owns the session claim
            // but this worker still has the in-memory agent_run to return.
            log::warn!(
                "Concurrent claim detected while transferring post-agent ownership for {}: {:#}. \
                 Another process may now own the minion; proceeding with this worker anyway.",
                wt_ctx.minion_id,
                e
            );
        }
        Err(e) => {
            // Transient registry error (IO, lock timeout). Registry still
            // points at the dead child PID, so a concurrent claimer could
            // observe a stale-PID entry — same failure shape #864 aims to
            // close, now visible instead of silent.
            log::warn!(
                "Failed to transfer registry ownership to worker PID for {}: {:#}. \
                 Registry may briefly allow concurrent claim.",
                wt_ctx.minion_id,
                e
            );
        }
    }

    // Persist token_usage in a separate update. This is not part of the
    // concurrency invariant: token counters are additive and not inspected
    // by the claim logic.
    if let Some(usage) = token_usage {
        let usage_minion_id = wt_ctx.minion_id.clone();
        if let Err(e) = with_registry(move |registry| {
            registry.update(&usage_minion_id, |info| {
                info.token_usage = Some(usage);
                info.last_activity = chrono::Utc::now();
            })
        })
        .await
        {
            log::warn!(
                "Failed to persist token usage for {}: {:#}",
                wt_ctx.minion_id,
                e
            );
        }
    }

    let agent_run = run_result?;
    let question = if agent_run.status.success() {
        super::question::asked_since(&wt_ctx.minion_dir, events_start).await
    } else {
        None
    };

    // Post final completion comment
    {
        progress_tracker.set_phase(MinionPhase::Completed);

        let final_message = if question.is_some() {
            "❓ Stopped with a question.".to_string()
        } else if agent_run.status.success() {
            if agent_run.token_usage.total_tokens() > 0 {
                format!(
                    "✅ Task completed successfully! (tokens: {})",
                    agent_run.token_usage.display_compact()
                )
            } else {
                "✅ Task completed successfully!".to_string()
            }
        } else if let Some(quota) = &agent_run.quota {
            format!(
                "⏸️ Paused: the `{}` agent's usage quota is exhausted ({}). \
                 Work resumes on the same branch after {}; to resume by hand run `gru resume {}`.",
                backend.config_key(),
                quota.message.replace('\n', " "),
                crate::agent_quota::format_until(quota.pause_until(chrono::Utc::now())),
                wt_ctx.minion_id
            )
        } else {
            "❌ Task failed.".to_string()
        };

        let update = progress_tracker.create_update(final_message);
        let comment_body = update.format_comment();

        if let Some(issue_num) = issue_ctx.issue_num {
            try_post_progress_comment(
                &issue_ctx.host,
                &issue_ctx.owner,
                &issue_ctx.repo,
                issue_num,
                &comment_body,
            )
            .await;
        }
    }

    // Finish the progress display
    if question.is_some() {
        progress.finish_with_message("❓ Stopped with a question");
    } else if agent_run.status.success() {
        progress.finish_with_message(&format!(
            "✅ Completed issue {}",
            issue_ctx
                .issue_num
                .map_or("?".to_string(), |n| n.to_string())
        ));
    } else if agent_run.quota.is_some() {
        progress.finish_with_message(&format!(
            "⏸️  Paused issue {} (agent quota exhausted)",
            issue_ctx
                .issue_num
                .map_or("?".to_string(), |n| n.to_string())
        ));
    } else {
        progress.finish_with_message(&format!(
            "❌ Failed to fix issue {}",
            issue_ctx
                .issue_num
                .map_or("?".to_string(), |n| n.to_string())
        ));
    }

    Ok(AgentResult {
        status: agent_run.status,
        captured_session_id: agent_run.captured_session_id,
        quota: agent_run.quota,
        question,
    })
}

/// Checks whether a tool name signals the edit/write family across backends,
/// e.g. Claude's `Edit`/`Write`/`NotebookEdit`, Codex's `file_change`,
/// Pi's lowercase `edit`/`write`, or Antigravity's `edit_file`/`write_to_file`/
/// `replace_file_content`/etc. Matching is case-insensitive so any backend's
/// casing convention is recognized without adding a literal per backend.
fn is_edit_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "edit"
            | "write"
            | "notebookedit"
            | "file_change"
            | "edit_file"
            | "write_file"
            | "write_to_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "notebook_edit"
            | "sed_file"
    )
}

/// Checks whether a tool name signals the shell-command family across backends,
/// e.g. Claude's `Bash`, Codex's `command`, Pi's lowercase `bash`, or
/// Antigravity's `run_command`.
fn is_command_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "bash" | "command" | "run_command"
    )
}

/// Determines the phase transition (if any) implied by a tool-use event.
///
/// Returns `Some(next_phase)` when the tool name and current phase warrant a
/// transition, or `None` when the event doesn't change the phase.
fn detect_phase_transition(
    tool_name: &str,
    input_summary: Option<&str>,
    previous_phase: MinionPhase,
) -> Option<MinionPhase> {
    if is_edit_tool(tool_name)
        && previous_phase != MinionPhase::Implementing
        && previous_phase != MinionPhase::Testing
    {
        return Some(MinionPhase::Implementing);
    }

    // Only transition from Implementing (not Planning) to keep phases sequential.
    if is_command_tool(tool_name) && previous_phase == MinionPhase::Implementing {
        if let Some(summary) = input_summary {
            if is_test_command(summary) {
                return Some(MinionPhase::Testing);
            }
        }
    }

    None
}

/// Checks whether a Bash tool input summary looks like a test command.
///
/// Matches common test runners and invocations (e.g., `cargo test`, `just test`,
/// `npm test`, `pytest`). The summary may start with "Run: " as produced by
/// the agent backends; this prefix is optional and will be stripped when present.
fn is_test_command(summary: &str) -> bool {
    // Strip the optional "Run: " prefix that agent backends prepend to Bash summaries
    let cmd = summary.strip_prefix("Run: ").unwrap_or(summary);
    let cmd_lower = cmd.to_lowercase();

    // Common test runner patterns (non-exhaustive; add new runners as needed)
    let test_patterns = [
        "cargo test",
        "cargo nextest",
        "just test",
        "just check", // runs fmt+lint+test+build; close enough to "testing"
        "npm test",
        "npm run test",
        "npx jest",
        "npx vitest",
        "yarn test",
        "pnpm test",
        "pytest",
        "python -m pytest",
        "python -m unittest",
        "go test",
        "make test",
        "gradle test",
        "./gradlew test",
        "mvn test",
        "bundle exec rspec",
        "rspec",
    ];

    test_patterns
        .iter()
        .any(|pattern| cmd_lower.starts_with(pattern))
}

/// Invokes the agent to address review comments by resuming `session_id`.
///
/// Fails without spawning anything if the session was never established
/// (the stored ID is still Gru's placeholder for a backend that assigns its
/// own), since resuming it would silently start an unrelated conversation.
///
/// A session ID the backend reported during the run has already been persisted to
/// the registry, and callers should use it for subsequent rounds (a pruned
/// conversation may come back with a replacement ID).
pub(super) async fn invoke_agent_for_reviews(
    backend: &dyn AgentBackend,
    wt_ctx: &WorktreeContext,
    session_id: &Uuid,
    session_established: Option<bool>,
    prompt: &str,
    timeout_opt: Option<&str>,
    github_host: &str,
) -> Result<ReviewRun> {
    invoke_agent_for_reviews_with(
        backend,
        wt_ctx,
        session_id,
        session_established,
        prompt,
        timeout_opt,
        github_host,
        session_id_persister(wt_ctx.minion_id.clone()),
    )
    .await
}

/// [`invoke_agent_for_reviews`] with an injectable session-ID callback, so
/// tests can observe persistence without touching the real registry.
#[allow(clippy::too_many_arguments)]
async fn invoke_agent_for_reviews_with(
    backend: &dyn AgentBackend,
    wt_ctx: &WorktreeContext,
    session_id: &Uuid,
    session_established: Option<bool>,
    prompt: &str,
    timeout_opt: Option<&str>,
    github_host: &str,
    on_session_id: SessionIdCallback,
) -> Result<ReviewRun> {
    if !is_session_established(backend, session_established) {
        anyhow::bail!(
            "Minion {} has no established {} session to resume (the agent never reported \
             its session ID). Address the review manually or start a new minion.",
            wt_ctx.minion_id,
            backend.name()
        );
    }

    let cmd = backend
        .build_resume_command(&wt_ctx.checkout_path, session_id, prompt, github_host)
        .context("Agent backend does not support resume")?;

    let events_start = super::question::events_end(&wt_ctx.minion_dir).await;
    let result = run_agent_with_stream_monitoring(
        cmd,
        backend,
        &wt_ctx.minion_dir,
        timeout_opt,
        None::<fn(&AgentEvent)>,
        None::<Box<dyn FnOnce(u32) + Send>>,
        Some(on_session_id),
    )
    .await?;

    let captured =
        result
            .captured_session_id
            .as_deref()
            .and_then(|sid| match Uuid::parse_str(sid) {
                Ok(id) => Some(id),
                Err(e) => {
                    log::warn!("⚠️  Ignoring non-UUID backend session ID '{}': {}", sid, e);
                    None
                }
            });

    if !result.status.success() {
        if result.quota.is_some() {
            return Err(ResponseQuotaPaused { captured }.into());
        }
        let exit_code = result.status.code().unwrap_or(EXIT_CODE_SIGNAL_TERMINATED);
        anyhow::bail!("Review response process exited with code {}", exit_code);
    }
    Ok(ReviewRun {
        captured,
        question: super::question::asked_since(&wt_ctx.minion_dir, events_start).await,
    })
}

/// A successful run of [`invoke_agent_for_reviews`].
#[derive(Debug)]
pub(super) struct ReviewRun {
    /// The session ID, for backends that report one.
    pub(super) captured: Option<Uuid>,
    /// The question the agent ended its turn with, if any.
    pub(super) question: Option<String>,
}

/// A review or comment response stopped because the agent's usage quota ran
/// out. The feedback is still unhandled and should be retried after the reset.
#[derive(Debug)]
pub(super) struct ResponseQuotaPaused {
    /// Session ID the backend reported before stopping, if any.
    pub(super) captured: Option<Uuid>,
}

impl std::fmt::Display for ResponseQuotaPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent usage quota exhausted while responding")
    }
}

impl std::error::Error for ResponseQuotaPaused {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_test_command_cargo_test() {
        assert!(is_test_command("Run: cargo test"));
        assert!(is_test_command("Run: cargo test --lib"));
        assert!(is_test_command("Run: cargo test -- --nocapture"));
    }

    #[test]
    fn test_is_test_command_just_test() {
        assert!(is_test_command("Run: just test"));
        assert!(is_test_command("Run: just test-verbose"));
        assert!(is_test_command("Run: just check"));
    }

    #[test]
    fn test_is_test_command_npm() {
        assert!(is_test_command("Run: npm test"));
        assert!(is_test_command("Run: npm run test"));
        assert!(is_test_command("Run: npx jest"));
        assert!(is_test_command("Run: npx vitest"));
    }

    #[test]
    fn test_is_test_command_python() {
        assert!(is_test_command("Run: pytest"));
        assert!(is_test_command("Run: pytest -v tests/"));
        assert!(is_test_command("Run: python -m pytest"));
        assert!(is_test_command("Run: python -m unittest"));
    }

    #[test]
    fn test_is_test_command_other_runners() {
        assert!(is_test_command("Run: go test ./..."));
        assert!(is_test_command("Run: make test"));
        assert!(is_test_command("Run: gradle test"));
        assert!(is_test_command("Run: ./gradlew test"));
        assert!(is_test_command("Run: mvn test"));
        assert!(is_test_command("Run: bundle exec rspec"));
        assert!(is_test_command("Run: rspec spec/"));
    }

    #[test]
    fn test_is_test_command_without_run_prefix() {
        // Should work without the "Run: " prefix
        assert!(is_test_command("cargo test"));
        assert!(is_test_command("pytest -v"));
    }

    #[test]
    fn test_is_test_command_false_positives() {
        // These should NOT be detected as test commands
        assert!(!is_test_command("Run: cargo build"));
        assert!(!is_test_command("Run: git status"));
        assert!(!is_test_command("Run: echo test"));
        assert!(!is_test_command("Run: cat test_helper.rs"));
        assert!(!is_test_command("Run: ls tests/"));
        assert!(!is_test_command("Run: cargo fmt"));
        assert!(!is_test_command("Run: cargo clippy"));
        assert!(!is_test_command("Run: npm install"));
        assert!(!is_test_command("Run: pip install pytest"));
    }

    #[test]
    fn test_is_test_command_case_insensitive() {
        assert!(is_test_command("Run: Cargo Test"));
        assert!(is_test_command("Run: CARGO TEST"));
        assert!(is_test_command("Run: PYTEST"));
    }

    #[test]
    fn test_is_test_command_nextest() {
        assert!(is_test_command("Run: cargo nextest run"));
        assert!(is_test_command("Run: cargo nextest run --lib"));
    }

    #[test]
    fn test_is_test_command_empty_and_no_match() {
        assert!(!is_test_command(""));
        assert!(!is_test_command("Run: "));
    }

    #[test]
    fn test_is_edit_tool_claude_names() {
        assert!(is_edit_tool("Edit"));
        assert!(is_edit_tool("Write"));
        assert!(is_edit_tool("NotebookEdit"));
    }

    #[test]
    fn test_is_edit_tool_mixed_case() {
        assert!(is_edit_tool("EDIT"));
        assert!(is_edit_tool("eDiT"));
        assert!(is_edit_tool("File_Change"));
    }

    #[test]
    fn test_is_edit_tool_codex_name() {
        assert!(is_edit_tool("file_change"));
    }

    #[test]
    fn test_is_edit_tool_pi_names_lowercase() {
        assert!(is_edit_tool("edit"));
        assert!(is_edit_tool("write"));
    }

    #[test]
    fn test_is_edit_tool_non_matches() {
        assert!(!is_edit_tool("Bash"));
        assert!(!is_edit_tool("Read"));
        assert!(!is_edit_tool("glob"));
    }

    #[test]
    fn test_is_command_tool_names() {
        assert!(is_command_tool("Bash"));
        assert!(is_command_tool("command"));
        assert!(is_command_tool("bash"));
        assert!(!is_command_tool("Edit"));
    }

    #[test]
    fn test_is_command_tool_mixed_case() {
        assert!(is_command_tool("BASH"));
        assert!(is_command_tool("Command"));
        assert!(is_command_tool("CoMmAnD"));
    }

    #[test]
    fn test_detect_phase_transition_claude_edit_starts_implementing() {
        assert_eq!(
            detect_phase_transition("Edit", None, MinionPhase::Planning),
            Some(MinionPhase::Implementing)
        );
    }

    #[test]
    fn test_detect_phase_transition_codex_file_change_starts_implementing() {
        assert_eq!(
            detect_phase_transition("file_change", None, MinionPhase::Planning),
            Some(MinionPhase::Implementing)
        );
    }

    #[test]
    fn test_detect_phase_transition_pi_edit_starts_implementing() {
        assert_eq!(
            detect_phase_transition("edit", None, MinionPhase::Planning),
            Some(MinionPhase::Implementing)
        );
        assert_eq!(
            detect_phase_transition("write", None, MinionPhase::Planning),
            Some(MinionPhase::Implementing)
        );
    }

    #[test]
    fn test_detect_phase_transition_edit_no_op_once_implementing_or_testing() {
        assert_eq!(
            detect_phase_transition("Edit", None, MinionPhase::Implementing),
            None
        );
        assert_eq!(
            detect_phase_transition("edit", None, MinionPhase::Testing),
            None
        );
    }

    #[test]
    fn test_detect_phase_transition_claude_bash_test_command_starts_testing() {
        assert_eq!(
            detect_phase_transition("Bash", Some("Run: cargo test"), MinionPhase::Implementing),
            Some(MinionPhase::Testing)
        );
    }

    #[test]
    fn test_detect_phase_transition_codex_command_test_starts_testing() {
        assert_eq!(
            detect_phase_transition(
                "command",
                Some("Run: cargo test"),
                MinionPhase::Implementing
            ),
            Some(MinionPhase::Testing)
        );
    }

    #[test]
    fn test_detect_phase_transition_pi_bash_lowercase_test_starts_testing() {
        assert_eq!(
            detect_phase_transition("bash", Some("Run: just test"), MinionPhase::Implementing),
            Some(MinionPhase::Testing)
        );
    }

    #[test]
    fn test_detect_phase_transition_command_ignored_outside_implementing() {
        assert_eq!(
            detect_phase_transition("Bash", Some("Run: cargo test"), MinionPhase::Planning),
            None
        );
    }

    #[test]
    fn test_detect_phase_transition_non_test_command_no_op() {
        assert_eq!(
            detect_phase_transition("Bash", Some("Run: git status"), MinionPhase::Implementing),
            None
        );
    }

    #[test]
    fn test_is_edit_tool_antigravity_names() {
        for name in [
            "edit_file",
            "write_file",
            "write_to_file",
            "replace_file_content",
            "multi_replace_file_content",
            "notebook_edit",
            "sed_file",
        ] {
            assert!(is_edit_tool(name), "{name} should be an edit tool");
        }
        assert!(!is_edit_tool("view_file"));
        assert!(!is_edit_tool("run_command"));
    }

    #[test]
    fn test_is_command_tool_antigravity_name() {
        assert!(is_command_tool("run_command"));
        assert!(!is_command_tool("view_file"));
        assert!(!is_command_tool("edit_file"));
    }

    #[test]
    fn test_detect_phase_transition_antigravity_edit_starts_implementing() {
        for name in ["edit_file", "write_to_file", "replace_file_content"] {
            assert_eq!(
                detect_phase_transition(name, Some("Edit: src/main.rs"), MinionPhase::Planning),
                Some(MinionPhase::Implementing),
                "{name}"
            );
        }
    }

    #[test]
    fn test_detect_phase_transition_antigravity_run_command_test_starts_testing() {
        assert_eq!(
            detect_phase_transition(
                "run_command",
                Some("Run: cargo test"),
                MinionPhase::Implementing
            ),
            Some(MinionPhase::Testing)
        );
        assert_eq!(
            detect_phase_transition(
                "run_command",
                Some("Run: cargo test"),
                MinionPhase::Planning
            ),
            None
        );
    }

    #[test]
    fn test_detect_phase_transition_unknown_tool_no_op() {
        assert_eq!(
            detect_phase_transition("Read", None, MinionPhase::Planning),
            None
        );
        assert_eq!(
            detect_phase_transition("glob", None, MinionPhase::Planning),
            None
        );
    }

    // --- Fresh-start prompts and review re-invocation ---

    use crate::agent::test_support::ScriptBackend;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn issue_ctx() -> IssueContext {
        IssueContext {
            owner: "o".to_string(),
            repo: "r".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: None,
        }
    }

    fn wt_ctx(minion_dir: PathBuf, session_established: Option<bool>) -> WorktreeContext {
        WorktreeContext {
            minion_id: "M001".to_string(),
            branch_name: "minion/issue-42-M001".to_string(),
            checkout_path: minion_dir.join("checkout"),
            minion_dir,
            session_id: Uuid::new_v4(),
            session_established,
        }
    }

    #[test]
    fn test_fresh_start_prompt_reloads_prompt_txt_and_keeps_resume_instructions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(PROMPT_FILENAME), "Original custom task").unwrap();
        let wt = wt_ctx(tmp.path().to_path_buf(), Some(false));

        let prompt = build_fresh_start_prompt(
            "prompt",
            &issue_ctx(),
            &wt,
            Some("truncated preview"),
            Some("Also update the docs"),
            0,
        );

        assert!(prompt.starts_with("Original custom task"), "{prompt}");
        assert!(prompt.contains("Also update the docs"), "{prompt}");
        assert!(!prompt.contains("truncated preview"), "{prompt}");
        assert!(
            !prompt.contains("/do"),
            "must not fall back to the do template"
        );
    }

    #[test]
    fn test_fresh_start_prompt_falls_back_to_stored_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = wt_ctx(tmp.path().to_path_buf(), Some(false));

        let prompt =
            build_fresh_start_prompt("prompt", &issue_ctx(), &wt, Some("stored task"), None, 0);

        assert_eq!(prompt, "stored task");
    }

    #[test]
    fn test_fresh_start_prompt_do_uses_issue_prompt_plus_resume_instructions() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = wt_ctx(tmp.path().to_path_buf(), Some(false));

        let prompt = build_fresh_start_prompt(
            "do",
            &issue_ctx(),
            &wt,
            Some("/do 42"),
            Some("Focus on tests"),
            0,
        );

        // No issue details → `build_fix_prompt` falls back to `/do <n>`.
        assert!(prompt.starts_with("/do 42"), "{prompt}");
        assert!(prompt.ends_with("Focus on tests"), "{prompt}");
    }

    #[test]
    fn test_fresh_start_prompt_without_resume_prompt_matches_full_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = wt_ctx(tmp.path().to_path_buf(), None);
        assert_eq!(
            build_fresh_start_prompt("do", &issue_ctx(), &wt, None, None, 3),
            build_full_prompt(&issue_ctx(), &wt, 3)
        );
    }

    #[test]
    fn test_do_prompt_explains_questions_only_if_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = wt_ctx(tmp.path().to_path_buf(), None);
        let mut issue = issue_ctx();
        issue.details = Some(crate::commands::fix::types::IssueDetails {
            title: "t".to_string(),
            body: "b".to_string(),
            labels: Vec::new(),
        });

        let prompt = build_full_prompt(&issue, &wt, 2);
        assert!(prompt.contains("<gru-question>"), "{prompt}");
        assert!(prompt.contains("can still ask: 2"), "{prompt}");
        let prompt = build_full_prompt(&issue, &wt, 0);
        assert!(!prompt.contains("gru-question"), "{prompt}");
        assert!(!prompt.contains("question_instructions"), "{prompt}");
    }

    fn recording_persister(calls: &Arc<Mutex<Vec<String>>>) -> SessionIdCallback {
        let calls = Arc::clone(calls);
        Box::new(move |sid: String| {
            Box::pin(async move {
                calls.lock().unwrap().push(sid);
                Ok(())
            })
        })
    }

    #[tokio::test]
    async fn test_invoke_agent_for_reviews_returns_and_persists_replacement_id() {
        // A pruned conversation comes back under a new backend-assigned ID:
        // it must be persisted and handed back for later rounds.
        let tmp = tempfile::tempdir().unwrap();
        let replacement = Uuid::new_v4();
        let backend = ScriptBackend::new(&format!("echo init:{replacement}"), true);
        let wt = wt_ctx(tmp.path().to_path_buf(), Some(true));
        let calls = Arc::new(Mutex::new(Vec::new()));

        let captured = invoke_agent_for_reviews_with(
            &backend,
            &wt,
            &wt.session_id,
            wt.session_established,
            "address reviews",
            None,
            "github.com",
            recording_persister(&calls),
        )
        .await
        .unwrap()
        .captured;

        assert_eq!(captured, Some(replacement));
        assert_eq!(*calls.lock().unwrap(), vec![replacement.to_string()]);
    }

    #[tokio::test]
    async fn test_invoke_agent_for_reviews_rejects_unestablished_session() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("spawned");
        let backend = ScriptBackend::new(&format!("touch {}", marker.display()), true);
        let wt = wt_ctx(tmp.path().to_path_buf(), None);
        let calls = Arc::new(Mutex::new(Vec::new()));

        let err = invoke_agent_for_reviews_with(
            &backend,
            &wt,
            &wt.session_id,
            wt.session_established,
            "address reviews",
            None,
            "github.com",
            recording_persister(&calls),
        )
        .await
        .unwrap_err();

        assert!(format!("{err:#}").contains("no established"), "{err:#}");
        assert!(!marker.exists(), "agent must not be spawned");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_invoke_agent_for_reviews_preassigned_backend_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = ScriptBackend::new("true", false);
        let wt = wt_ctx(tmp.path().to_path_buf(), None);
        let calls = Arc::new(Mutex::new(Vec::new()));

        let captured = invoke_agent_for_reviews_with(
            &backend,
            &wt,
            &wt.session_id,
            wt.session_established,
            "address reviews",
            None,
            "github.com",
            recording_persister(&calls),
        )
        .await
        .unwrap()
        .captured;

        assert_eq!(captured, None);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_invoke_agent_for_reviews_reports_quota_exhaustion() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().join("gru")).unwrap();
        let backend = ScriptBackend::new("echo 'usage limit reached' >&2; exit 1", false);
        let wt = wt_ctx(tmp.path().to_path_buf(), None);
        let calls = Arc::new(Mutex::new(Vec::new()));

        let err = invoke_agent_for_reviews_with(
            &backend,
            &wt,
            &wt.session_id,
            wt.session_established,
            "address reviews",
            None,
            "github.com",
            recording_persister(&calls),
        )
        .await
        .unwrap_err();

        assert!(
            err.downcast_ref::<ResponseQuotaPaused>().is_some(),
            "{err:#}"
        );
    }
}
