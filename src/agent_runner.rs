//! Generic agent runner that works with any `AgentBackend` implementation.
//!
//! This module provides `run_agent_with_stream_monitoring`, the backend-agnostic
//! replacement for `run_claude_with_stream_monitoring`. It reads lines from the
//! agent process's stdout, delegates parsing to `AgentBackend::parse_events()`,
//! and passes normalized `AgentEvent` values to the caller's callback.

use crate::agent::{AgentBackend, AgentEvent, TimestampedEventRef, TokenUsage};
use crate::agent_quota::{QuotaExhausted, QuotaTarget, QuotaTracker};
use crate::silence_watchdog::{SilenceContext, SilenceLimits, SilenceWatchdog};
use anyhow::{Context, Result};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::time::{timeout, Duration};

/// Exit code returned when a process is terminated by a signal (shell convention).
pub(crate) const EXIT_CODE_SIGNAL_TERMINATED: i32 = 128;

/// Awaited callback invoked once with the agent's PID, right after it spawns.
///
/// Runs alongside the agent, so a slow write doesn't hold up reading its output or
/// its timeout, but is awaited before the runner returns. That way the write that
/// records the PID can't land after the caller's cleanup, even if the agent exits
/// immediately.
pub(crate) type SpawnCallback =
    Box<dyn FnOnce(u32) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Awaited, fallible callback invoked once with the session ID a backend
/// assigned to the current invocation (see `AgentBackend::captured_session_id`).
///
/// This is awaited inline by the stream loop so the write completes before Gru
/// reads further events or returns, even when the child exits immediately. An `Err` aborts the run: the child is killed and the
/// error is returned from `run_agent_with_stream_monitoring`.
pub(crate) type SessionIdCallback =
    Box<dyn FnOnce(String) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send>;

/// Builds the `on_session_id` callback that persists a captured session ID
/// onto `minion_id`'s registry entry (see
/// `minion_registry::persist_captured_session_id`).
pub(crate) fn session_id_persister(minion_id: String) -> SessionIdCallback {
    Box::new(move |sid: String| {
        Box::pin(crate::minion_registry::persist_captured_session_id(
            minion_id, sid,
        ))
    })
}

/// Internal CLI contract: exit code returned by `gru do` when it detects that
/// another live Minion is already working on the same issue. Lab uses this to
/// short-circuit label restoration and retry handling for duplicate detection —
/// restoring the ready label would just respawn into the same already-running
/// condition and loop forever.
///
/// Code 3 (not 1 or 2): clap reserves 2 for argument-parsing errors; 1 is the
/// generic catch-all. 3 is outside both ranges and not reserved by any
/// convention relevant here (SIGINT = 130, panic = 101).
pub(crate) const EXIT_ALREADY_RUNNING: i32 = 3;

/// Internal CLI contract: exit code returned by `gru do` / `gru resume` when
/// the agent stopped because its usage quota is exhausted. The Minion stays
/// resumable and the agent's pause is recorded in `agent_quota`; Lab
/// requeues the issue for the reset time without counting a retry attempt.
pub(crate) const EXIT_QUOTA_EXHAUSTED: i32 = 4;

/// Maps an agent's raw exit code onto one that can't be mistaken for Gru's
/// reserved `gru do`/`gru resume` exit codes (`EXIT_ALREADY_RUNNING`,
/// `EXIT_QUOTA_EXHAUSTED`), which Lab interprets specially.
pub(crate) fn non_reserved_exit_code(code: i32) -> i32 {
    if code == EXIT_ALREADY_RUNNING || code == EXIT_QUOTA_EXHAUSTED {
        1
    } else {
        code
    }
}

/// How long to keep draining the agent's stderr after it exits. A
/// grandchild that inherited the pipe can hold it open indefinitely.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Errors from the agent runner that indicate the task is stuck or timed out.
///
/// These are typed errors so callers can reliably detect blocked states via
/// `downcast_ref::<AgentRunnerError>()` rather than fragile string matching.
#[derive(Debug)]
pub(crate) enum AgentRunnerError {
    /// The task exceeded its configured maximum timeout (--timeout flag).
    MaxTimeout(Duration),
    /// No stream events for `INACTIVITY_STUCK_SECS`, whether or not the
    /// agent's processes were still working.
    InactivityStuck {
        minutes: u64,
        context: SilenceContext,
    },
    /// No output from the agent process for `seconds`, and no process-tree
    /// activity for the current phase's idle limit (see `silence_watchdog`).
    StreamTimeout {
        seconds: u64,
        context: SilenceContext,
    },
}

impl std::fmt::Display for AgentRunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentRunnerError::MaxTimeout(d) => {
                write!(f, "Task exceeded maximum timeout of {:?}", d)
            }
            AgentRunnerError::InactivityStuck { minutes, context } => {
                write!(
                    f,
                    "No activity for {} minutes {} - task appears stuck",
                    minutes, context
                )
            }
            AgentRunnerError::StreamTimeout { seconds, context } => {
                write!(
                    f,
                    "Timeout: agent process hasn't produced output in {} seconds {}",
                    seconds, context
                )
            }
        }
    }
}

impl std::error::Error for AgentRunnerError {}

/// Returns true if the error indicates the task is stuck or timed out,
/// meaning it should be labeled `gru:blocked` instead of `gru:failed`.
pub(crate) fn is_stuck_or_timeout_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<AgentRunnerError>().is_some()
}

/// Result of running an agent session, including exit status and token usage.
#[derive(Debug)]
pub(crate) struct AgentRunResult {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) token_usage: TokenUsage,
    /// Session ID the backend assigned to this invocation, if it reported one
    /// (see `AgentBackend::captured_session_id`). Always `None` for backends
    /// that honor Gru's pre-generated session ID.
    pub(crate) captured_session_id: Option<String>,
    /// Set when the process exited non-zero after reporting that its usage
    /// quota is exhausted. The runner has already recorded the agent's
    /// pause (see `agent_quota::record_quota_async`).
    pub(crate) quota: Option<QuotaExhausted>,
}

/// Parses a timeout string into a Duration.
/// Supports formats like "10s", "5m", "1h", "30".
pub(crate) fn parse_timeout(timeout_str: &str) -> Result<Duration> {
    let timeout_str = timeout_str.trim();

    // Try to parse as plain seconds first
    if let Ok(secs) = timeout_str.parse::<u64>() {
        return Ok(Duration::from_secs(secs));
    }

    // Parse with unit suffix
    if timeout_str.len() < 2 {
        anyhow::bail!(
            "Invalid timeout format: '{}'. Expected format: <number>[s|m|h]",
            timeout_str
        );
    }

    let (num_str, unit) = timeout_str.split_at(timeout_str.len() - 1);
    let num: u64 = num_str.parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid timeout format: '{}'. Expected format: <number>[s|m|h]",
            timeout_str
        )
    })?;

    match unit {
        "s" => Ok(Duration::from_secs(num)),
        "m" => {
            let secs = num
                .checked_mul(60)
                .ok_or_else(|| anyhow::anyhow!("Timeout value too large"))?;
            Ok(Duration::from_secs(secs))
        }
        "h" => {
            let secs = num
                .checked_mul(3600)
                .ok_or_else(|| anyhow::anyhow!("Timeout value too large"))?;
            Ok(Duration::from_secs(secs))
        }
        _ => anyhow::bail!(
            "Invalid timeout unit: '{}'. Supported units: s (seconds), m (minutes), h (hours)",
            unit
        ),
    }
}

/// Logs an `AgentEvent` to events.jsonl in the given directory.
///
/// Each event is wrapped in a `TimestampedEvent` so the wall-clock time
/// is persisted alongside the event data.
pub(crate) async fn log_event(dir: &Path, event: &AgentEvent) -> Result<()> {
    let events_file = dir.join("events.jsonl");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&events_file)
        .await
        .context("Failed to open events.jsonl")?;

    let ts = chrono::Utc::now().to_rfc3339();
    let timestamped = TimestampedEventRef { ts: &ts, event };
    let json = serde_json::to_string(&timestamped)?;
    file.write_all(json.as_bytes()).await?;
    file.write_all(b"\n").await?;
    file.flush().await?;
    Ok(())
}

/// Runs an agent with stream monitoring and timeout detection.
///
/// Spawns the pre-built command, reads stdout line by line, and delegates
/// parsing to `backend.parse_events()`. Normalized `AgentEvent` values are
/// passed to `output_callback` and logged to `events.jsonl`.
///
/// `events_dir` is the directory where `events.jsonl` will be written.
/// This is typically the minion directory, separate from the git checkout
/// where the agent runs (which is set via `cmd.current_dir()` by the caller).
///
/// `on_spawn` is started with the child PID immediately after the process is
/// spawned, and has finished when this function returns.
///
/// `on_session_id` is awaited at most once, as soon as
/// `backend.captured_session_id()` first returns `Some` after parsing a line.
/// If it returns `Err`, the child is killed and the error is returned.
pub(crate) async fn run_agent_with_stream_monitoring<F>(
    cmd: TokioCommand,
    backend: &dyn AgentBackend,
    events_dir: &Path,
    timeout_opt: Option<&str>,
    output_callback: Option<F>,
    on_spawn: Option<SpawnCallback>,
    on_session_id: Option<SessionIdCallback>,
) -> Result<AgentRunResult>
where
    F: FnMut(&AgentEvent),
{
    run_agent_with_limits(
        cmd,
        backend,
        events_dir,
        timeout_opt,
        output_callback,
        on_spawn,
        on_session_id,
        SilenceLimits::default(),
    )
    .await
}

/// Makes commands the agent runs fail fast instead of waiting for input nobody
/// will give. A `CI` value from the user's own environment is kept.
fn make_non_interactive(cmd: &mut TokioCommand) {
    cmd.stdin(std::process::Stdio::null());
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("CI").is_none() {
        cmd.env("CI", "1");
    }
}

/// [`run_agent_with_stream_monitoring`] with explicit silence limits.
#[allow(clippy::too_many_arguments)]
async fn run_agent_with_limits<F>(
    cmd: TokioCommand,
    backend: &dyn AgentBackend,
    events_dir: &Path,
    timeout_opt: Option<&str>,
    output_callback: Option<F>,
    on_spawn: Option<SpawnCallback>,
    on_session_id: Option<SessionIdCallback>,
    limits: SilenceLimits,
) -> Result<AgentRunResult>
where
    F: FnMut(&AgentEvent),
{
    let mut spawn_task = None;
    let result = run_agent(
        cmd,
        backend,
        events_dir,
        timeout_opt,
        output_callback,
        on_spawn,
        on_session_id,
        limits,
        &mut spawn_task,
    )
    .await;
    if let Some(task) = spawn_task {
        if let Err(e) = task.await {
            log::warn!("on_spawn callback failed: {e}");
        }
    }
    result
}

/// The run itself. Leaves the task running `on_spawn` in `spawn_task`, for the
/// caller to await however the run ends.
#[allow(clippy::too_many_arguments)]
async fn run_agent<F>(
    mut cmd: TokioCommand,
    backend: &dyn AgentBackend,
    events_dir: &Path,
    timeout_opt: Option<&str>,
    mut output_callback: Option<F>,
    on_spawn: Option<SpawnCallback>,
    mut on_session_id: Option<SessionIdCallback>,
    limits: SilenceLimits,
    spawn_task: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<AgentRunResult>
where
    F: FnMut(&AgentEvent),
{
    backend.preflight(&cmd)?;
    make_non_interactive(&mut cmd);
    // Lends slots to the agent's builds until this function returns.
    let _build_jobs = crate::build_jobs::limit(&mut cmd).await;
    // Ensure stdout is piped so we can read the agent's event stream.
    // This is defensive — backends should already set this in build_command(),
    // but forcing it here prevents silent failures from misconfigured commands.
    cmd.stdout(std::process::Stdio::piped());
    // Pipe stderr too so quota messages printed there can be detected. It is
    // forwarded line by line to our own stderr, so terminals and log files
    // see the same output as before.
    cmd.stderr(std::process::Stdio::piped());

    // Marks the agent as this Minion's, whoever becomes its parent.
    let minion_dir = std::fs::canonicalize(events_dir).unwrap_or_else(|_| events_dir.into());
    cmd.env(crate::agent::MINION_DIR_ENV, minion_dir);

    // Clear any usage accumulated by a prior invocation before spawning
    // this one. A backend instance is reused across independent
    // invocations (e.g. `ci.rs`'s CI-fix retry loop), and this must happen
    // unconditionally here rather than relying on a stream-start event
    // (e.g. Pi's `session`/`agent_start`, Codex's `thread.started`): if the
    // new process exits before ever emitting that event — a startup or
    // auth failure with no JSON stdout — the previous invocation's totals
    // would otherwise leak into this one's `final_usage()` result below.
    backend.reset_usage();
    // Same reasoning for any session ID captured by a prior invocation: a
    // process that dies before reporting its own ID must not inherit the
    // previous run's.
    backend.reset_session();

    // Spawn the command. Error context captured before spawn() consumes any
    // borrow of `cmd` — see `agent::spawn_error_context` for why this names
    // the exact binary/config key rather than surfacing a bare OS error.
    let mut child = cmd
        .spawn()
        .with_context(|| crate::agent::spawn_error_context(backend, &cmd, ""))?;

    // Report the child PID to the caller if a callback was provided.
    if let Some(callback) = on_spawn {
        if let Some(pid) = child.id() {
            *spawn_task = Some(tokio::spawn(callback(pid)));
        }
    }

    // Get the stdout handle
    let stdout = child
        .stdout
        .take()
        .context("Failed to capture stdout from agent process")?;

    let mut reader = BufReader::new(stdout);

    // Shared so detections, and an unterminated last line, survive if the
    // forwarding task has to be aborted (a grandchild still holding the pipe
    // after the agent exits).
    let stderr_quota = std::sync::Arc::new(std::sync::Mutex::new(StderrQuotaState::default()));
    let stderr_task = child.stderr.take().map(|stderr| {
        let state = stderr_quota.clone();
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut out = tokio::io::stderr();
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Forward each chunk as soon as it's read, so `\r`
                        // progress redraws show up without waiting for a
                        // newline. Write errors are ignored: a closed stderr
                        // must not stop quota detection. Tokio's stderr does
                        // the blocking write off the runtime's worker threads.
                        let _ = out.write_all(&chunk[..n]).await;
                        let _ = out.flush().await;
                        state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .feed(&chunk[..n]);
                    }
                }
            }
        })
    });

    // Quota detections from stdout: non-JSON lines, structured error
    // records, and `AgentEvent::Error` messages.
    let mut stdout_quota = QuotaTracker::default();
    // When the runner last read a tool event from stdout (see
    // `STDERR_QUOTA_GRACE`).
    let mut last_work_progress_at: Option<Instant> = None;

    // Parse timeout if provided
    let max_timeout = if let Some(timeout_str) = timeout_opt {
        Some(parse_timeout(timeout_str)?)
    } else {
        None
    };

    // Track task start time for overall timeout
    let task_start = Instant::now();

    // Accumulate token usage across the session
    let mut token_usage = TokenUsage::default();

    // Tracks whether the backend ever emitted `Finished { usage: Some(_) }`
    // during the stream. If it never does (e.g. because a backend's
    // inferred session-end marker never fires in the real CLI), we fall
    // back to `backend.final_usage()` below so accumulated input/cache
    // totals aren't silently lost.
    let mut got_finished_usage = false;

    // First session ID the backend reported during this invocation.
    let mut captured_session_id: Option<String> = None;

    // Process stream output asynchronously with timeout and error handling
    let stream_result: Result<()> = async {
        let mut watchdog = SilenceWatchdog::new(limits, Instant::now());
        let mut buf = Vec::new();

        loop {
            // Check overall task timeout
            if let Some(max_duration) = max_timeout {
                let elapsed = task_start.elapsed();
                if elapsed >= max_duration {
                    log::info!("⏱️  Task timeout reached ({:?})", max_duration);
                    log::info!("📝 Events saved to events.jsonl");
                    return Err(AgentRunnerError::MaxTimeout(max_duration).into());
                }
            }

            // Keep up with the process tree while output is arriving too, so
            // that a worker whose launcher exits meanwhile isn't lost.
            watchdog.track_tree(child.id(), Instant::now()).await;

            // Read the next line, waking up regularly to check on a silent
            // agent. `read_until` leaves a partly read line in `buf` when the
            // timeout drops it, so the next read continues that line.
            // (`read_line` would lose it.)
            let buffered = buf.len();
            let read = timeout(watchdog.poll_interval(), reader.read_until(b'\n', &mut buf)).await;
            match read {
                Ok(result) => {
                    result.context("Failed to read line from agent stream")?;
                }
                Err(_) => {
                    if buf.len() > buffered {
                        watchdog.on_output(Instant::now());
                    } else {
                        watchdog.sample_activity(child.id()).await;
                    }
                    watchdog.check(Instant::now())?;
                    continue;
                }
            }

            if buf.is_empty() {
                // Stream ended normally
                break;
            }
            let line = String::from_utf8(std::mem::take(&mut buf))
                .context("Failed to read line from agent stream")?;

            watchdog.on_output(Instant::now());
            let trimmed = line.trim();
            if trimmed.is_empty() {
                watchdog.check(Instant::now())?;
                continue;
            }

            // Any non-empty line counts as activity for inactivity detection.
            // This ensures we don't treat the task as stuck when the backend
            // chooses to skip certain lines (e.g., logs, banners, non-JSON).
            watchdog.on_line(Instant::now());

            // Parse the line through the backend
            let events = backend.parse_events(trimmed);
            watchdog.on_scope(backend.line_scope(trimmed));

            // Tool activity after a quota message on stdout means the CLI
            // recovered (extra usage, an internal retry) and kept working,
            // so that message no longer explains how the run ends. stderr
            // detections are left alone: stdout is buffered, so a tool event
            // read now may predate a quota error already read from stderr.
            if events.iter().any(is_work_progress) {
                stdout_quota.clear();
                last_work_progress_at = Some(Instant::now());
            }

            // Watch for quota messages. JSON lines are only inspected
            // through the backend's error hook so tool output can't match.
            if serde_json::from_str::<serde_json::Value>(trimmed).is_err() {
                stdout_quota.observe(trimmed);
            } else if let Some(report) = backend.quota_limit(trimmed) {
                stdout_quota.report(report);
            } else if let Some(text) = backend.quota_error_text(trimmed) {
                stdout_quota.observe(&text);
            }

            for event in events {
                watchdog.on_event(&event);

                // Log the event to events.jsonl
                log_event(events_dir, &event).await?;

                if matches!(event, AgentEvent::Finished { usage: Some(_) }) {
                    got_finished_usage = true;
                }
                if let AgentEvent::Error { message } = &event {
                    stdout_quota.observe(message);
                }

                // Accumulate token usage from events
                accumulate_token_usage(&mut token_usage, &event);

                // Call custom callback if provided
                if let Some(ref mut callback) = output_callback {
                    callback(&event);
                }
            }

            // Persist a backend-assigned session ID the moment it appears,
            // before reading any further output, so a later crash or kill
            // still leaves the real ID on disk. Runs after the line's events
            // are logged so the `init` event reaches events.jsonl even if
            // persisting fails. Only the first reported ID is kept, so the
            // returned ID always matches what was persisted.
            if captured_session_id.is_none() {
                if let Some(sid) = backend.captured_session_id() {
                    captured_session_id = Some(sid.clone());
                    if let Some(callback) = on_session_id.take() {
                        callback(sid)
                            .await
                            .context("Failed to persist backend-assigned session ID")?;
                    }
                }
            }
        }

        Ok(())
    }
    .await;

    // If the backend never surfaced a `Finished { usage: Some(_) }` event
    // (e.g. Codex's inferred `thread.completed` session-end marker doesn't
    // match the real CLI's output, or the stream ended abnormally before
    // reaching it), recover whatever usage the backend accumulated
    // internally rather than silently reporting zero input/cache tokens.
    if !got_finished_usage {
        if let Some(usage) = backend.final_usage() {
            accumulate_token_usage(
                &mut token_usage,
                &AgentEvent::Finished { usage: Some(usage) },
            );
        }
    }

    // Close our end of the stdout pipe so the child isn't blocked writing
    // to a pipe with no reader, which would cause child.wait() to hang.
    drop(reader);

    // On stream error (timeout / stuck / stream-timeout), kill the child so it
    // terminates promptly rather than running indefinitely after we've stopped
    // consuming its output.
    if stream_result.is_err() {
        let _ = child.kill().await;
    }

    // Always wait for the process
    let mut status = child.wait().await.context("Failed to wait for child")?;

    // Some CLIs (Pi in JSON mode) exit 0 after a failed request and report
    // the failure only in the stream. Treat that as a failed run, so callers
    // don't count it as a success and quota detection (gated on a failed
    // exit) can see it. The message already went through `stdout_quota` as
    // an `AgentEvent::Error`.
    if let Some(message) = backend.take_terminal_error() {
        if status.success() && stream_result.is_ok() {
            log::warn!(
                "Agent '{}' exited 0 but its run ended with an error: {}",
                backend.config_key(),
                message
            );
            status = failed_exit_status();
        }
    }

    let mut quota_tracker = stdout_quota;
    if let Some(mut task) = stderr_task {
        match timeout(STDERR_DRAIN_TIMEOUT, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::debug!("stderr forwarding task failed: {}", e),
            Err(_) => {
                log::debug!("Agent stderr still open after exit; stopping forwarding");
                task.abort();
            }
        }
    }
    let stderr_tracker =
        std::mem::take(&mut *stderr_quota.lock().unwrap_or_else(|e| e.into_inner())).finish();
    let stderr_hit_at = stderr_tracker.hit_at();
    if let Some(hit) = stderr_tracker.into_hit() {
        if stderr_hit_is_stale(stderr_hit_at, last_work_progress_at) {
            log::debug!("Ignoring stderr quota message: the agent kept working after it");
        } else {
            quota_tracker.merge(hit);
        }
    }

    // Now check if there was a stream error
    stream_result?;

    // A quota message only counts if the run failed on its own: a successful
    // run that printed one (e.g. a warning about an approaching limit)
    // finished its work, and a signal or Ctrl-C ended it for another reason.
    let quota = quota_tracker
        .into_hit()
        .filter(|_| is_quota_exit_status(&status));
    if let Some(hit) = &quota {
        record_quota_pause(backend, hit).await;
    }

    // Return the exit status and token usage for caller to handle
    Ok(AgentRunResult {
        status,
        token_usage,
        captured_session_id,
        quota,
    })
}

/// How long after a stderr quota message stdout tool events may still be
/// buffered output from before it. Tool events read later than this mean the
/// agent kept working, so the message doesn't explain how the run ended.
const STDERR_QUOTA_GRACE: Duration = Duration::from_secs(2);

/// Whether a stderr quota detection seen at `hit_at` is outdated because the
/// runner read stdout tool events well after it.
///
/// Both times are taken when the runner reads the line, not when the agent
/// wrote it. If the stdout reader falls more than the grace window behind
/// (heavy load), older buffered tool events can make a real stderr quota
/// error look stale. That is deliberately biased toward not pausing: the run
/// is then handled as an ordinary failure, which is the conservative outcome.
fn stderr_hit_is_stale(hit_at: Option<Instant>, last_work_progress_at: Option<Instant>) -> bool {
    match (hit_at, last_work_progress_at) {
        (Some(hit), Some(progress)) => progress > hit + STDERR_QUOTA_GRACE,
        _ => false,
    }
}

/// Whether `event` shows the agent still doing work (calling tools).
fn is_work_progress(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::ToolUse { .. } | AgentEvent::ToolResult { .. }
    )
}

/// Whether an exit could have been caused by a quota error: a non-zero exit
/// code, excluding signal deaths and the conventional SIGINT/SIGTERM codes
/// (130, 143) a wrapper reports when the user interrupts the run.
fn is_quota_exit_status(status: &std::process::ExitStatus) -> bool {
    matches!(status.code(), Some(code) if code != 0 && code != 130 && code != 143)
}

/// Quota detection state for the agent's stderr: the tracker plus the bytes
/// of a line not yet ended by `\n`/`\r`.
#[derive(Default)]
struct StderrQuotaState {
    tracker: QuotaTracker,
    pending: Vec<u8>,
}

impl StderrQuotaState {
    fn feed(&mut self, chunk: &[u8]) {
        for line in split_stderr_lines(&mut self.pending, chunk) {
            self.tracker.observe(&line);
        }
    }

    /// The tracker, after checking any unterminated last line (a quota
    /// message printed without a newline, possibly by a run whose forwarding
    /// task had to be aborted).
    fn finish(mut self) -> QuotaTracker {
        if !self.pending.is_empty() {
            let rest = String::from_utf8_lossy(&self.pending).into_owned();
            self.tracker.observe(&rest);
        }
        self.tracker
    }
}

/// Longest stderr line kept for quota detection. Longer runs of output with
/// no line break are passed on in pieces, so the buffer can't grow without
/// bound.
const MAX_STDERR_LINE_LEN: usize = 8192;

/// Appends `chunk` to `pending` and returns the complete lines in it. Both
/// `\n` and `\r` end a line, so `\r` progress redraws don't pile up. A line
/// longer than [`MAX_STDERR_LINE_LEN`] is returned in pieces.
fn split_stderr_lines(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    for &byte in chunk {
        if byte == b'\n' || byte == b'\r' {
            if !pending.is_empty() {
                lines.push(String::from_utf8_lossy(pending).into_owned());
                pending.clear();
            }
        } else {
            pending.push(byte);
            if pending.len() >= MAX_STDERR_LINE_LEN {
                lines.push(String::from_utf8_lossy(pending).into_owned());
                pending.clear();
            }
        }
    }
    lines
}

/// An exit status with code 1, for a run that exited 0 but reported a
/// terminal error (see `AgentBackend::take_terminal_error`).
fn failed_exit_status() -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(1 << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(1)
    }
}

/// Logs a detected quota error and records the shared pause for what the
/// limit covers. The pause file update runs on the blocking pool (see
/// `agent_quota::record_quota_async`).
async fn record_quota_pause(backend: &dyn AgentBackend, hit: &QuotaExhausted) {
    let source = if hit.reset_at.is_some() {
        "reset time reported by the agent"
    } else {
        "default pause; the agent gave no reset time"
    };
    log::warn!(
        "⏸️  Agent '{}' quota exhausted: {} ({})",
        backend.config_key(),
        hit.message,
        source
    );
    let until = hit.pause_until(chrono::Utc::now());
    crate::agent_quota::record_quota_async(&QuotaTarget::of(backend), hit, until).await;
}

/// Accumulates token usage from an `AgentEvent` into a running total.
pub(crate) fn accumulate_token_usage(total: &mut TokenUsage, event: &AgentEvent) {
    match event {
        AgentEvent::Started { usage: Some(usage) } => {
            total.input_tokens += usage.input_tokens;
            if let Some(cache_creation) = usage.cache_creation_input_tokens {
                *total.cache_creation_input_tokens.get_or_insert(0) += cache_creation;
            }
            if let Some(cache_read) = usage.cache_read_input_tokens {
                *total.cache_read_input_tokens.get_or_insert(0) += cache_read;
            }
            if let Some(cost) = usage.cost {
                *total.cost.get_or_insert(0.0) += cost;
            }
        }
        AgentEvent::MessageComplete {
            usage: Some(usage), ..
        } => {
            total.output_tokens += usage.output_tokens;
        }
        AgentEvent::Finished {
            usage: Some(usage), ..
        } => {
            // Some backends report aggregate usage only at session end.
            // Accumulate all fields so we don't silently drop final totals.
            total.add(usage);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_timeout_with_seconds() {
        assert_eq!(parse_timeout("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_timeout("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_timeout("1s").unwrap(), Duration::from_secs(1));
    }

    #[test]
    fn test_parse_timeout_with_minutes() {
        assert_eq!(parse_timeout("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_timeout("1m").unwrap(), Duration::from_secs(60));
        assert_eq!(parse_timeout("15m").unwrap(), Duration::from_secs(900));
    }

    #[test]
    fn test_parse_timeout_with_hours() {
        assert_eq!(parse_timeout("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_timeout("2h").unwrap(), Duration::from_secs(7200));
    }

    #[test]
    fn test_parse_timeout_with_plain_number() {
        assert_eq!(parse_timeout("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_timeout("300").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn test_parse_timeout_with_whitespace() {
        assert_eq!(parse_timeout(" 10s ").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_timeout("  5m  ").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn test_parse_timeout_rejects_invalid_input() {
        assert!(parse_timeout("").is_err());
        assert!(parse_timeout("abc").is_err());
        assert!(parse_timeout("10x").is_err());
        assert!(parse_timeout("-10s").is_err());
        assert!(parse_timeout("s").is_err());
    }

    #[test]
    fn test_parse_timeout_invalid_unit() {
        assert!(parse_timeout("10d").is_err());
    }

    #[test]
    fn test_parse_timeout_invalid_number() {
        assert!(parse_timeout("12.5m").is_err());
    }

    #[test]
    fn test_accumulate_token_usage_started() {
        let mut total = TokenUsage::default();
        let event = AgentEvent::Started {
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 0,
                cache_creation_input_tokens: Some(200),
                cache_read_input_tokens: Some(100),
                cost: Some(0.01),
            }),
        };
        accumulate_token_usage(&mut total, &event);
        assert_eq!(total.input_tokens, 1000);
        assert_eq!(total.cache_creation_input_tokens, Some(200));
        assert_eq!(total.cache_read_input_tokens, Some(100));
        assert_eq!(total.cost, Some(0.01));
    }

    #[test]
    fn test_accumulate_token_usage_message_complete() {
        let mut total = TokenUsage::default();
        let event = AgentEvent::MessageComplete {
            stop_reason: Some("end_turn".to_string()),
            usage: Some(TokenUsage {
                input_tokens: 0,
                output_tokens: 500,
                ..Default::default()
            }),
        };
        accumulate_token_usage(&mut total, &event);
        assert_eq!(total.output_tokens, 500);
    }

    #[test]
    fn test_accumulate_token_usage_message_complete_ignores_input_and_cache() {
        // MessageComplete only ever contributes output_tokens. Backends that
        // report input/cache usage per-turn (Codex, Pi) must surface session
        // totals via `Finished` instead of here, to avoid double-counting
        // when a turn's usage is also folded into a backend's running total.
        let mut total = TokenUsage::default();
        let event = AgentEvent::MessageComplete {
            stop_reason: Some("end_turn".to_string()),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                cache_creation_input_tokens: Some(50),
                cache_read_input_tokens: Some(200),
                cost: Some(0.01),
            }),
        };
        accumulate_token_usage(&mut total, &event);
        assert_eq!(total.input_tokens, 0);
        assert_eq!(total.output_tokens, 500);
        assert_eq!(total.cache_creation_input_tokens, None);
        assert_eq!(total.cache_read_input_tokens, None);
        assert_eq!(total.cost, None);
    }

    #[test]
    fn test_accumulate_token_usage_no_double_count_message_complete_and_finished() {
        // Simulates a Pi/Codex-style session: each turn emits MessageComplete
        // with per-turn output tokens, and the backend reports accumulated
        // input/cache totals (output left at 0) once in a final `Finished`
        // event. The combined total must equal the true sum, not double it.
        let mut total = TokenUsage::default();

        accumulate_token_usage(
            &mut total,
            &AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: Some(TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 500,
                    ..Default::default()
                }),
            },
        );
        accumulate_token_usage(
            &mut total,
            &AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: Some(TokenUsage {
                    input_tokens: 2000,
                    output_tokens: 300,
                    ..Default::default()
                }),
            },
        );
        accumulate_token_usage(
            &mut total,
            &AgentEvent::Finished {
                usage: Some(TokenUsage {
                    input_tokens: 3000,
                    output_tokens: 0,
                    cache_creation_input_tokens: Some(50),
                    cache_read_input_tokens: Some(200),
                    cost: Some(0.05),
                }),
            },
        );

        assert_eq!(total.input_tokens, 3000);
        assert_eq!(total.output_tokens, 800);
        assert_eq!(total.cache_creation_input_tokens, Some(50));
        assert_eq!(total.cache_read_input_tokens, Some(200));
        assert_eq!(total.cost, Some(0.05));
    }

    #[test]
    fn test_accumulate_token_usage_multiple_turns() {
        let mut total = TokenUsage::default();

        // First turn: input tokens from Started
        accumulate_token_usage(
            &mut total,
            &AgentEvent::Started {
                usage: Some(TokenUsage {
                    input_tokens: 1000,
                    cache_creation_input_tokens: Some(200),
                    cache_read_input_tokens: Some(100),
                    ..Default::default()
                }),
            },
        );

        // First turn: output tokens from MessageComplete
        accumulate_token_usage(
            &mut total,
            &AgentEvent::MessageComplete {
                stop_reason: Some("tool_use".to_string()),
                usage: Some(TokenUsage {
                    output_tokens: 500,
                    ..Default::default()
                }),
            },
        );

        // Second turn: more input tokens
        accumulate_token_usage(
            &mut total,
            &AgentEvent::Started {
                usage: Some(TokenUsage {
                    input_tokens: 2000,
                    cache_read_input_tokens: Some(500),
                    ..Default::default()
                }),
            },
        );

        // Second turn: more output tokens
        accumulate_token_usage(
            &mut total,
            &AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: Some(TokenUsage {
                    output_tokens: 300,
                    ..Default::default()
                }),
            },
        );

        assert_eq!(total.input_tokens, 3000);
        assert_eq!(total.output_tokens, 800);
        assert_eq!(total.cache_creation_input_tokens, Some(200));
        assert_eq!(total.cache_read_input_tokens, Some(600));
        assert_eq!(total.total_tokens(), 3800);
    }

    #[test]
    fn test_accumulate_token_usage_finished() {
        let mut total = TokenUsage::default();
        accumulate_token_usage(
            &mut total,
            &AgentEvent::Finished {
                usage: Some(TokenUsage {
                    input_tokens: 5000,
                    output_tokens: 2000,
                    cache_creation_input_tokens: Some(300),
                    cache_read_input_tokens: Some(100),
                    cost: Some(0.02),
                }),
            },
        );
        assert_eq!(total.input_tokens, 5000);
        assert_eq!(total.output_tokens, 2000);
        assert_eq!(total.cache_creation_input_tokens, Some(300));
        assert_eq!(total.cache_read_input_tokens, Some(100));
        assert_eq!(total.cost, Some(0.02));
    }

    #[test]
    fn test_accumulate_ignores_no_usage() {
        let mut total = TokenUsage::default();
        accumulate_token_usage(&mut total, &AgentEvent::Started { usage: None });
        accumulate_token_usage(&mut total, &AgentEvent::Ping);
        accumulate_token_usage(
            &mut total,
            &AgentEvent::TextDelta {
                text: "hello".to_string(),
            },
        );
        assert_eq!(total.total_tokens(), 0);
    }

    #[test]
    fn test_is_stuck_or_timeout_error() {
        let err: anyhow::Error = AgentRunnerError::InactivityStuck {
            minutes: 20,
            context: crate::silence_watchdog::SilenceContext {
                phase: crate::silence_watchdog::Phase::RunningTool,
                activity: crate::silence_watchdog::TreeActivity::LastActive { seconds: 4 },
            },
        }
        .into();
        assert!(is_stuck_or_timeout_error(&err));

        let err: anyhow::Error = AgentRunnerError::StreamTimeout {
            seconds: 300,
            context: crate::silence_watchdog::SilenceContext {
                phase: crate::silence_watchdog::Phase::RunningTool,
                activity: crate::silence_watchdog::TreeActivity::Idle,
            },
        }
        .into();
        assert!(is_stuck_or_timeout_error(&err));

        let err: anyhow::Error = AgentRunnerError::MaxTimeout(Duration::from_secs(600)).into();
        assert!(is_stuck_or_timeout_error(&err));

        let err = anyhow::anyhow!("some other error");
        assert!(!is_stuck_or_timeout_error(&err));
    }

    /// Stub backend simulating a CLI (like Codex, if `thread.completed` turns
    /// out not to be real) that reports per-turn input/cache usage via
    /// `MessageComplete` but exits without ever emitting a `Finished` event.
    /// Used to verify `run_agent_with_stream_monitoring`'s EOF fallback to
    /// `backend.final_usage()`.
    struct NoFinishedEventBackend {
        accumulated: std::sync::Mutex<TokenUsage>,
    }

    impl AgentBackend for NoFinishedEventBackend {
        fn name(&self) -> &str {
            "no-finished-event"
        }

        fn process_names(&self) -> &[&str] {
            &[]
        }

        fn build_command(
            &self,
            _worktree_path: &Path,
            _session_id: &uuid::Uuid,
            _prompt: &str,
            _github_host: &str,
        ) -> TokioCommand {
            unimplemented!("not exercised by this test")
        }

        fn parse_events(&self, line: &str) -> Vec<AgentEvent> {
            // Lines are "<input>,<output>,<cache_read>" — every "turn" adds
            // to internal state but only ever returns a MessageComplete,
            // never a Finished, mirroring a CLI whose real terminal event
            // doesn't match what the backend guessed.
            let parts: Vec<u64> = line.split(',').filter_map(|p| p.parse().ok()).collect();
            let [input, output, cache_read] = parts[..] else {
                return Vec::new();
            };
            {
                let mut acc = self.accumulated.lock().unwrap();
                acc.input_tokens += input;
                *acc.cache_read_input_tokens.get_or_insert(0) += cache_read;
            }
            vec![AgentEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                usage: Some(TokenUsage {
                    input_tokens: input,
                    output_tokens: output,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: Some(cache_read),
                    ..Default::default()
                }),
            }]
        }

        fn build_resume_command(
            &self,
            _worktree_path: &Path,
            _session_id: &uuid::Uuid,
            _prompt: &str,
            _github_host: &str,
        ) -> Option<TokioCommand> {
            None
        }

        fn build_interactive_resume_command(
            &self,
            _worktree_path: &Path,
            _session_id: &uuid::Uuid,
            _github_host: &str,
        ) -> Option<TokioCommand> {
            None
        }

        fn build_interactive_command(
            &self,
            _cwd: &Path,
            _system_prompt: &str,
            _initial_prompt: Option<&str>,
            _github_host: Option<&str>,
        ) -> Option<TokioCommand> {
            None
        }

        fn build_oneshot_command(
            &self,
            _worktree_path: &Path,
            _prompt_arg: &str,
            _github_host: &str,
        ) -> TokioCommand {
            unimplemented!("not exercised by this test")
        }

        fn build_judge_command(
            &self,
            _worktree_path: &Path,
            _prompt_arg: &str,
            _github_host: &str,
        ) -> TokioCommand {
            unimplemented!("not exercised by this test")
        }

        fn build_ci_fix_command(
            &self,
            _worktree_path: &Path,
            _prompt: &str,
            _github_host: &str,
        ) -> TokioCommand {
            unimplemented!("not exercised by this test")
        }

        fn final_usage(&self) -> Option<TokenUsage> {
            Some(self.accumulated.lock().unwrap().clone())
        }

        fn reset_usage(&self) {
            *self.accumulated.lock().unwrap() = TokenUsage::default();
        }
    }

    #[tokio::test]
    async fn test_run_agent_recovers_usage_via_final_usage_on_eof() {
        // Simulates a backend whose inferred session-end event never
        // fires in the real CLI (the concern raised on #914/#927 about
        // Codex's `thread.completed`): the process exits cleanly after
        // emitting per-turn usage but no `Finished` event. Without the
        // `final_usage()` fallback, input/cache totals would be lost.
        let backend = NoFinishedEventBackend {
            accumulated: std::sync::Mutex::new(TokenUsage::default()),
        };

        let mut cmd = TokioCommand::new("sh");
        cmd.arg("-c").arg("printf '1000,500,200\\n2000,300,100\\n'");

        let events_dir = tempfile::tempdir().unwrap();

        let result = run_agent_with_stream_monitoring(
            cmd,
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.token_usage.input_tokens, 3000);
        assert_eq!(
            result.token_usage.output_tokens, 800,
            "output still comes from per-turn MessageComplete"
        );
        assert_eq!(result.token_usage.cache_read_input_tokens, Some(300));
    }

    #[tokio::test]
    async fn test_run_agent_resets_usage_before_next_invocation() {
        // A backend instance is reused across independent invocations
        // (e.g. ci.rs's CI-fix retry loop). run_agent_with_stream_monitoring
        // must clear accumulated usage before spawning each invocation's
        // process — unconditionally, not by relying on a stream-start event
        // that a crashed/no-output process might never emit — so a second,
        // usage-free invocation doesn't inherit the first invocation's totals.
        let backend = NoFinishedEventBackend {
            accumulated: std::sync::Mutex::new(TokenUsage::default()),
        };
        let events_dir = tempfile::tempdir().unwrap();

        let mut first_cmd = TokioCommand::new("sh");
        first_cmd.arg("-c").arg("printf '1000,500,200\\n'");
        let first = run_agent_with_stream_monitoring(
            first_cmd,
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(first.token_usage.input_tokens, 1000);

        // Second invocation's process produces no usage-bearing output at
        // all (e.g. it failed before emitting anything recognizable).
        let mut second_cmd = TokioCommand::new("sh");
        second_cmd.arg("-c").arg("true");
        let second = run_agent_with_stream_monitoring(
            second_cmd,
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            second.token_usage.input_tokens, 0,
            "must not inherit the first invocation's totals"
        );
    }

    use crate::agent::test_support::ScriptBackend;
    use std::sync::{Arc, Mutex};

    /// Builds an `on_session_id` callback that records each call and then
    /// returns `result`.
    fn recording_callback(
        calls: &Arc<Mutex<Vec<String>>>,
        result: fn() -> Result<()>,
    ) -> SessionIdCallback {
        let calls = Arc::clone(calls);
        Box::new(move |sid: String| {
            Box::pin(async move {
                // Yield so a non-awaited implementation would observably race.
                tokio::task::yield_now().await;
                calls.lock().unwrap().push(sid);
                result()
            })
        })
    }

    fn sh(script: &str) -> TokioCommand {
        let mut cmd = TokioCommand::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[tokio::test]
    async fn test_on_spawn_finishes_before_return_on_fast_failure() {
        // The agent is long gone by the time its PID is recorded.
        let recorded = Arc::new(Mutex::new(None));
        let on_spawn: SpawnCallback = {
            let recorded = recorded.clone();
            Box::new(move |pid| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    *recorded.lock().unwrap() = Some(pid);
                })
            })
        };
        let events_dir = tempfile::tempdir().unwrap();
        let result = run_agent_with_stream_monitoring(
            sh("exit 7"),
            &ScriptBackend::new("", false),
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            Some(on_spawn),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert!(recorded.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn test_slow_on_spawn_does_not_delay_reading_output() {
        let read = Arc::new(tokio::sync::Notify::new());
        let on_spawn: SpawnCallback = {
            let read = read.clone();
            // Only finishes once an event has been read.
            Box::new(move |_| Box::pin(async move { read.notified().await }))
        };
        let events_dir = tempfile::tempdir().unwrap();
        let backend = ScriptBackend::new("", false);
        let run = run_agent_with_stream_monitoring(
            sh("echo tool:Bash"),
            &backend,
            events_dir.path(),
            None,
            Some(move |_: &AgentEvent| read.notify_one()),
            Some(on_spawn),
            None,
        );
        let result = timeout(Duration::from_secs(30), run).await;
        assert!(result.expect("deadlock").unwrap().status.success());
    }

    #[tokio::test]
    async fn test_on_session_id_awaited_once_before_return_on_fast_failure() {
        // The CLI reports its session ID and then exits non-zero immediately.
        // The callback must have completed by the time the runner returns, and
        // must fire only once even if the ID is reported again.
        let backend = ScriptBackend::new("", true);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let events_dir = tempfile::tempdir().unwrap();

        let result = run_agent_with_stream_monitoring(
            sh("printf 'init:abc\\ninit:abc\\n'; exit 3"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            Some(recording_callback(&calls, || Ok(()))),
        )
        .await
        .unwrap();

        assert_eq!(result.status.code(), Some(3));
        assert_eq!(result.captured_session_id.as_deref(), Some("abc"));
        assert_eq!(*calls.lock().unwrap(), vec!["abc".to_string()]);
    }

    #[tokio::test]
    async fn test_captured_session_id_matches_persisted_first_id() {
        // If a backend reports a second, different ID, the returned ID must
        // still be the one handed to the callback, so in-memory state never
        // diverges from the registry.
        let backend = ScriptBackend::new("", true);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let events_dir = tempfile::tempdir().unwrap();

        let result = run_agent_with_stream_monitoring(
            sh("printf 'init:first\\ninit:second\\n'"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            Some(recording_callback(&calls, || Ok(()))),
        )
        .await
        .unwrap();

        assert_eq!(result.captured_session_id.as_deref(), Some("first"));
        assert_eq!(*calls.lock().unwrap(), vec!["first".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn test_build_without_a_slot_is_only_stuck_if_idle() {
        use fs2::FileExt;
        let tmp = tempfile::tempdir().unwrap();
        let _workspace = crate::workspace::set_test_workspace(tmp.path().join("gru")).unwrap();
        let config = tmp.path().join("config.toml");
        std::fs::write(&config, "[daemon]\nbuild_jobs = 1\n").unwrap();
        let _config = crate::config::set_test_config_path(config);
        // Another Minion's build has the only slot.
        let slots = tmp.path().join("gru/state/build_jobs");
        std::fs::create_dir_all(&slots).unwrap();
        let slot = std::fs::File::create(slots.join("0.lock")).unwrap();
        slot.lock_exclusive().unwrap();

        let out = tmp.path().join("out");
        let run = |script: &str| {
            let mut cmd = sh(script);
            cmd.env("OUT", &out);
            let limits = SilenceLimits {
                poll: Duration::from_millis(300),
                idle: Duration::from_millis(1500),
                model_idle: Duration::from_millis(1500),
                warning: Duration::from_secs(60),
                hard_cap: Duration::from_secs(60),
            };
            let backend = ScriptBackend::new("", false);
            let callback = None::<fn(&AgentEvent)>;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // Whatever runs these tests may have set them.
            let build_vars = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS", "CARGO_BUILD_JOBS"];
            temp_env::with_vars_unset(build_vars, || {
                runtime.block_on(run_agent_with_limits(
                    cmd,
                    &backend,
                    tmp.path(),
                    None,
                    callback,
                    None,
                    None,
                    limits,
                ))
            })
        };
        // Has the pipe open, like a build, and gets no slot. Its one job keeps it
        // busy for longer than an agent may be idle.
        let waiting = r#"printf %s "$CARGO_MAKEFLAGS" > "$OUT"
            exec 3<>"${CARGO_MAKEFLAGS##*fifo:}"
            (sleep 4; kill $$) & while :; do :; done"#;
        assert_eq!(
            run(waiting).unwrap().status.code(),
            None,
            "ended by its own kill"
        );
        let flags = std::fs::read_to_string(&out).unwrap();
        assert!(flags.starts_with("-j --jobserver-auth=fifo:/"), "{flags}");

        // Tests that hang have the pipe open too, but are idle.
        let hung = r#"exec 3<>"${CARGO_MAKEFLAGS##*fifo:}" && exec sleep 4"#;
        let err = run(hung).unwrap_err();
        assert!(is_stuck_or_timeout_error(&err));
    }

    #[tokio::test]
    async fn test_on_session_id_error_kills_child_and_returns_err() {
        // A failed persist must abort the run instead of letting the agent
        // keep working with a stale placeholder ID on disk.
        let backend = ScriptBackend::new("", true);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let events_dir = tempfile::tempdir().unwrap();
        let started = Instant::now();

        let err = run_agent_with_stream_monitoring(
            sh("printf 'init:abc\\n'; exec sleep 30"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            Some(recording_callback(&calls, || {
                Err(anyhow::anyhow!("registry locked"))
            })),
        )
        .await
        .unwrap_err();

        assert!(
            format!("{:#}", err).contains("registry locked"),
            "unexpected error: {:#}",
            err
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "child should be killed rather than waited on"
        );
        let logged = std::fs::read_to_string(events_dir.path().join("events.jsonl")).unwrap();
        assert!(
            !logged.is_empty(),
            "the init line's events must be logged before persisting"
        );
    }

    #[tokio::test]
    async fn test_no_captured_session_id_when_backend_reports_none() {
        let backend = ScriptBackend::new("", false);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let events_dir = tempfile::tempdir().unwrap();

        let result = run_agent_with_stream_monitoring(
            sh("printf 'hello\\n'"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            Some(recording_callback(&calls, || Ok(()))),
        )
        .await
        .unwrap();

        assert_eq!(result.captured_session_id, None);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_run_agent_resets_captured_session_before_spawn() {
        // A reused backend must not report the previous invocation's ID when
        // the next process dies before reporting its own.
        let backend = ScriptBackend::new("", true);
        *backend.captured.lock().unwrap() = Some("stale".to_string());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let events_dir = tempfile::tempdir().unwrap();

        let result = run_agent_with_stream_monitoring(
            sh("exit 1"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            Some(recording_callback(&calls, || Ok(()))),
        )
        .await
        .unwrap();

        assert_eq!(result.captured_session_id, None);
        assert!(calls.lock().unwrap().is_empty());
    }

    async fn run_script(script: &str) -> AgentRunResult {
        let backend = crate::agent::test_support::ScriptBackend::new(script, false);
        let events_dir = tempfile::tempdir().unwrap();
        run_agent_with_stream_monitoring(
            sh(script),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap()
    }

    /// Pi's JSON-mode output for a run whose provider request failed, as
    /// `Agent::handleRunFailure` emits it (message_start / message_end /
    /// turn_end / agent_end with a `stopReason: "error"` assistant message),
    /// wrapped in a shell script that then exits `exit_code`.
    fn pi_failed_run_script(error: &str, will_retry: bool, exit_code: i32) -> String {
        let msg = format!(
            r#"{{"role":"assistant","content":[{{"type":"text","text":""}}],"provider":"openai","model":"gpt-x","stopReason":"error","errorMessage":"{error}","timestamp":1}}"#
        );
        let lines = [
            r#"{"type":"agent_start"}"#.to_string(),
            format!(r#"{{"type":"message_start","message":{msg}}}"#),
            format!(r#"{{"type":"message_end","message":{msg}}}"#),
            format!(r#"{{"type":"turn_end","message":{msg},"toolResults":[]}}"#),
            format!(r#"{{"type":"agent_end","messages":[{msg}],"willRetry":{will_retry}}}"#),
        ];
        let quoted: Vec<String> = lines.iter().map(|l| format!("'{l}'")).collect();
        format!("printf '%s\\n' {}; exit {exit_code}", quoted.join(" "))
    }

    async fn run_pi_script(script: &str) -> AgentRunResult {
        let backend = crate::pi_backend::PiBackend::default();
        let events_dir = tempfile::tempdir().unwrap();
        run_agent_with_stream_monitoring(
            sh(script),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap()
    }

    /// The pause on a built-in agent with default settings.
    fn pause_on(agent: &str) -> Option<crate::agent_quota::QuotaPause> {
        crate::agent_quota::paused_until(&crate::agent_registry::quota_target(agent, None))
    }

    fn script_pause() -> Option<crate::agent_quota::QuotaPause> {
        crate::agent_quota::backend_paused_until(&ScriptBackend::new("", false))
    }

    /// Runs `backend` on a script that prints `lines` and exits 1.
    async fn run_failing_claude(
        backend: &crate::claude_backend::ClaudeBackend,
        lines: &[String],
        dir: &std::path::Path,
    ) -> AgentRunResult {
        let script = format!("cat <<'EOF'\n{}\nEOF\nexit 1", lines.join("\n"));
        run_agent_with_stream_monitoring(
            sh(&script),
            backend,
            dir,
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap()
    }

    /// The records Claude Code 2.1.352 writes when a request is refused by
    /// `limit_type` (unrelated fields trimmed).
    fn claude_limit_records(limit_type: &str, resets_at: i64, text: &str) -> Vec<String> {
        vec![
            format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{resets_at},"rateLimitType":"{limit_type}","isUsingOverage":false}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"model":"<synthetic>","role":"assistant","content":[{{"type":"text","text":"{text}"}}]}},"error":"rate_limit"}}"#
            ),
            format!(r#"{{"type":"result","subtype":"success","is_error":true,"result":"{text}"}}"#),
        ]
    }

    #[tokio::test]
    async fn test_claude_opus_limit_pauses_only_opus_on_that_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let claude = |binary: &str, model: Option<&str>| {
            crate::claude_backend::ClaudeBackend::new(
                None,
                Some(binary.to_string()),
                model.map(str::to_string),
            )
        };
        let pause = |binary: &str, model: Option<&str>| {
            crate::agent_quota::backend_paused_until(&claude(binary, model)).map(|p| p.until)
        };

        let resets_at = chrono::Utc::now().timestamp() + 2 * 86_400;
        // The text's own reset time is far off, so the result shows that the
        // structured record's is used.
        let text = "You've hit your Opus limit · resets in 5m";
        let lines = claude_limit_records("seven_day_opus", resets_at, text);
        let result = run_failing_claude(&claude("claude", Some("opus")), &lines, tmp.path()).await;
        let hit = result.quota.expect("quota detected");
        assert_eq!(hit.model.as_deref(), Some("opus"));
        assert_eq!(hit.message, text);

        let reset = chrono::DateTime::from_timestamp(resets_at, 0);
        assert_eq!(pause("claude", Some("opus")), reset);
        assert_eq!(pause("claude", Some("claude-opus-5-5")), reset);
        assert_eq!(pause("claude", Some("sonnet")), None);
        assert_eq!(pause("claude-work", Some("opus")), None);

        // A general limit covers the other models, but not the other binary.
        let lines = claude_limit_records(
            "five_hour",
            resets_at,
            "You've hit your 5-hour limit · resets in 5m",
        );
        run_failing_claude(&claude("claude", Some("opus")), &lines, tmp.path()).await;
        assert_eq!(pause("claude", Some("sonnet")), reset);
        assert_eq!(pause("claude", None), reset);
        assert_eq!(pause("claude-work", Some("sonnet")), None);
    }

    #[tokio::test]
    async fn test_claude_limit_passed_before_another_failure_does_not_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let resets_at = chrono::Utc::now().timestamp() + 86_400;
        let mut lines = claude_limit_records("seven_day", resets_at, "API Error: 500");
        // A later request got through before the run failed.
        let served = lines[0].replace("rejected", "allowed");
        lines.insert(1, served);
        let backend = crate::claude_backend::ClaudeBackend::default();
        let result = run_failing_claude(&backend, &lines, tmp.path()).await;
        assert!(result.quota.is_none());
        assert!(crate::agent_quota::list_pauses().is_empty());
    }

    #[tokio::test]
    async fn test_claude_transient_and_fast_limits_do_not_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        // A transient 429 is `rejected` too, without a limit type.
        let event = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false}}"#;
        for text in [
            "API Error: Server is temporarily limiting requests (not your usage limit) · This request would exceed your account's rate limit.",
            "You've hit your fast limit",
        ] {
            let mut lines = claude_limit_records("", 0, text);
            lines[0] = event.to_string();
            let backend = crate::claude_backend::ClaudeBackend::default();
            let result = run_failing_claude(&backend, &lines, tmp.path()).await;
            assert!(result.quota.is_none(), "{text}");
        }
        assert!(crate::agent_quota::list_pauses().is_empty());
    }

    #[tokio::test]
    async fn test_pi_zero_exit_quota_failure_is_a_quota_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let script = pi_failed_run_script(
            "429 You exceeded your current quota, please check your plan and billing details.",
            false,
            0,
        );
        let result = run_pi_script(&script).await;
        assert!(!result.status.success(), "terminal error must fail the run");
        assert!(result.quota.is_some(), "quota detected despite exit 0");
        assert!(pause_on("pi").is_some());
    }

    #[tokio::test]
    async fn test_claude_five_hour_limit_pauses_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let backend = crate::claude_backend::ClaudeBackend::default();
        let script = r#"cat <<'EOF'
{"type":"assistant","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"You've hit your 5-hour limit · resets 3:40am (America/New_York)"}]},"error":"rate_limit"}
{"type":"result","subtype":"success","is_error":true,"result":"You've hit your 5-hour limit · resets 3:40am (America/New_York)"}
EOF
exit 1"#;
        let result = run_agent_with_stream_monitoring(
            sh(script),
            &backend,
            tmp.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();

        // `gru do` exits with EXIT_QUOTA_EXHAUSTED when this is set, which
        // Lab requeues without counting a failure.
        let hit = result.quota.expect("quota detected");
        let pause = pause_on("claude").expect("pause recorded");
        assert_eq!(pause.message, hit.message);
        // The runner reads the real clock, so `reset_at` is `None` (default
        // pause) if 3:40am next falls in a daylight-saving gap. Parsing is
        // covered with a fixed clock in `agent_quota` and `claude_backend`.
        if let Some(reset_at) = hit.reset_at {
            assert_eq!(pause.until, reset_at);
        }
    }

    #[tokio::test]
    async fn test_pi_zero_exit_other_failure_fails_without_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let script = pi_failed_run_script("500 Internal server error", false, 0);
        let result = run_pi_script(&script).await;
        assert!(!result.status.success());
        assert!(result.quota.is_none());
        assert!(pause_on("pi").is_none());
    }

    #[tokio::test]
    async fn test_pi_retried_failure_then_success_is_a_success() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        // Pi retries a rate-limited request itself (`willRetry`), and the
        // retry succeeds.
        let failed = pi_failed_run_script("429 Rate limit exceeded", true, 0);
        let failed = failed.trim_end_matches("; exit 0");
        let script = format!(
            "{failed}; printf '%s\\n' '{{\"type\":\"agent_start\"}}' \
             '{{\"type\":\"agent_end\",\"messages\":[{{\"role\":\"assistant\",\"stopReason\":\"stop\"}}]}}'; exit 0"
        );
        let result = run_pi_script(&script).await;
        assert!(result.status.success());
        assert!(result.quota.is_none());
    }

    #[tokio::test]
    async fn test_pi_quota_text_in_tool_result_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        // A tool result that mentions a quota, and a successful run.
        let script = r#"printf '%s\n' '{"type":"agent_start"}' '{"type":"tool_execution_end","toolCallId":"t1","toolName":"read","result":{"content":[{"type":"text","text":"Error: You exceeded your current quota"}]},"isError":true}' '{"type":"agent_end","messages":[{"role":"toolResult","stopReason":"error","errorMessage":"You exceeded your current quota"},{"role":"assistant","stopReason":"stop"}]}'; exit 0"#;
        let result = run_pi_script(script).await;
        assert!(result.status.success());
        assert!(result.quota.is_none());
    }

    #[test]
    fn test_stderr_state_checks_unterminated_last_line() {
        let mut state = StderrQuotaState::default();
        state.feed(b"progress\rQuota exceeded. Resets in 2h");
        assert!(state.finish().into_hit().is_some());
    }

    #[test]
    fn test_split_stderr_lines() {
        let mut pending = Vec::new();
        assert!(split_stderr_lines(&mut pending, b"Quota exceeded. Resets").is_empty());
        assert_eq!(
            split_stderr_lines(&mut pending, b" in 2h\nnext"),
            vec!["Quota exceeded. Resets in 2h".to_string()]
        );
        // `\r` redraws end lines too; empty segments are dropped.
        assert_eq!(
            split_stderr_lines(&mut pending, b"\r\n|\r/\r"),
            vec!["next".to_string(), "|".to_string(), "/".to_string()]
        );
        assert!(pending.is_empty());
        // A long run with no line break is passed on in bounded pieces.
        let long = vec![b'x'; MAX_STDERR_LINE_LEN * 2 + 5];
        let lines = split_stderr_lines(&mut pending, &long);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.len() == MAX_STDERR_LINE_LEN));
        assert_eq!(pending.len(), 5);
    }

    #[tokio::test]
    async fn test_quota_on_unterminated_stderr_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let result = run_script("printf 'usage limit reached' >&2; exit 1").await;
        assert!(result.quota.is_some());
    }

    #[tokio::test]
    async fn test_quota_on_stderr_is_detected_and_pause_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script(
            "echo 'Individual quota reached. Please upgrade. Resets in' >&2; \
             echo '2h30m.' >&2; exit 1",
        )
        .await;

        let hit = result.quota.expect("quota detected");
        let secs = hit
            .reset_at
            .unwrap()
            .signed_duration_since(chrono::Utc::now())
            .num_seconds();
        assert!((2 * 3600 + 29 * 60..=2 * 3600 + 30 * 60).contains(&secs));
        let pause = script_pause().expect("pause recorded");
        assert_eq!(pause.until, hit.reset_at.unwrap());
    }

    #[tokio::test]
    async fn test_quota_on_plain_stdout_line_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script("echo 'You have hit your usage limit.'; exit 2").await;
        assert!(result.quota.is_some());
        assert!(result.quota.unwrap().reset_at.is_none());
    }

    #[tokio::test]
    async fn test_quota_message_on_successful_run_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script("echo 'usage limit reached, resets in 1h' >&2; exit 0").await;
        assert!(result.status.success());
        assert!(result.quota.is_none());
        assert!(script_pause().is_none());
    }

    #[tokio::test]
    async fn test_quota_text_inside_json_lines_is_ignored() {
        // JSON stdout lines (e.g. tool output) are only inspected through the
        // backend's `quota_error_text` hook, which ScriptBackend doesn't set.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result =
            run_script(r#"echo '{"content":"usage limit reached, resets in 1h"}'; exit 1"#).await;
        assert!(!result.status.success());
        assert!(result.quota.is_none());
    }

    #[tokio::test]
    async fn test_quota_message_followed_by_tool_use_is_ignored() {
        // The CLI reported a limit, then kept working (extra usage, an
        // internal retry); the later failure isn't a quota exit.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result =
            run_script("echo 'usage limit reached, resets in 1h'; echo 'tool:Bash'; exit 1").await;
        assert!(!result.status.success());
        assert!(result.quota.is_none());
        assert!(script_pause().is_none());
    }

    #[tokio::test]
    async fn test_stderr_quota_followed_by_later_tool_use_is_ignored() {
        // The CLI warned on stderr, then kept working well past the
        // pipe-buffer race window before failing for another reason.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script(
            "echo 'usage limit reached, resets in 1h' >&2; sleep 3; echo 'tool:Bash'; exit 1",
        )
        .await;
        assert!(!result.status.success());
        assert!(result.quota.is_none());
        assert!(script_pause().is_none());
    }

    #[test]
    fn test_stderr_hit_is_stale() {
        let now = Instant::now();
        assert!(!stderr_hit_is_stale(None, Some(now)));
        assert!(!stderr_hit_is_stale(Some(now), None));
        // Buffered stdout read just after (or before) the stderr hit.
        assert!(!stderr_hit_is_stale(
            Some(now),
            Some(now + Duration::from_millis(500))
        ));
        assert!(!stderr_hit_is_stale(
            Some(now + Duration::from_secs(1)),
            Some(now)
        ));
        // Tool activity well after it.
        assert!(stderr_hit_is_stale(
            Some(now),
            Some(now + Duration::from_secs(10))
        ));
    }

    #[tokio::test]
    async fn test_stderr_quota_survives_stdout_tool_events() {
        // No sleep: the stderr reader may see the quota error before the
        // runner reads the (older, buffered) stdout tool event, or after.
        // Either order must still count as a quota exit.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script(
            "echo 'tool:Bash'; echo 'usage limit reached, resets in 1h' >&2; \
             echo 'tool:Read'; exit 1",
        )
        .await;
        assert!(result.quota.is_some());
    }

    #[tokio::test]
    async fn test_quota_message_on_interrupted_run_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let result = run_script("echo 'usage limit reached' >&2; exit 130").await;
        assert!(result.quota.is_none());
        let result = run_script("echo 'usage limit reached' >&2; kill -TERM $$").await;
        assert!(result.status.code().is_none());
        assert!(result.quota.is_none());
        assert!(script_pause().is_none());
    }

    #[test]
    fn test_non_reserved_exit_code() {
        assert_eq!(non_reserved_exit_code(EXIT_ALREADY_RUNNING), 1);
        assert_eq!(non_reserved_exit_code(EXIT_QUOTA_EXHAUSTED), 1);
        assert_eq!(non_reserved_exit_code(2), 2);
        assert_eq!(non_reserved_exit_code(137), 137);
    }

    #[tokio::test]
    async fn test_grandchild_holding_stderr_does_not_hang_runner() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();

        let started = std::time::Instant::now();
        // The background sleep keeps the stderr pipe open after `sh` exits.
        let result =
            run_script("sleep 10 >/dev/null & echo 'usage limit reached' >&2; exit 1").await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "runner waited for the grandchild: {:?}",
            started.elapsed()
        );
        assert!(result.quota.is_some());
    }

    #[test]
    fn test_make_non_interactive_sets_env() {
        let mut cmd = sh("true");
        make_non_interactive(&mut cmd);
        let envs: std::collections::HashMap<_, _> = cmd.as_std().get_envs().collect();
        let get = |key: &str| envs.get(std::ffi::OsStr::new(key)).copied().flatten();
        assert_eq!(get("GIT_TERMINAL_PROMPT"), Some(std::ffi::OsStr::new("0")));
        if std::env::var_os("CI").is_none() {
            assert_eq!(get("CI"), Some(std::ffi::OsStr::new("1")));
        } else {
            assert_eq!(get("CI"), None, "the user's value is inherited");
        }
    }

    /// Runs `script` with limits short enough to test.
    async fn run_with_short_limits(
        script: &str,
        idle: Duration,
        hard_cap: Duration,
    ) -> Result<AgentRunResult> {
        let events_dir = tempfile::tempdir().unwrap();
        run_agent_with_limits(
            sh(script),
            &ScriptBackend::new("", false),
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
            SilenceLimits {
                poll: Duration::from_millis(250),
                idle,
                model_idle: idle,
                warning: idle,
                hard_cap,
            },
        )
        .await
    }

    #[tokio::test]
    async fn test_stdin_is_closed() {
        // `cat` returns at once on a closed stdin and hangs on an open one.
        let result =
            run_with_short_limits("cat", Duration::from_secs(20), Duration::from_secs(30)).await;
        assert!(result.unwrap().status.success());
    }

    #[tokio::test]
    async fn test_silent_idle_agent_is_stopped() {
        let err = run_with_short_limits(
            "sleep 60; true",
            Duration::from_secs(1),
            Duration::from_secs(30),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<AgentRunnerError>(),
            Some(AgentRunnerError::StreamTimeout { .. })
        ));
    }

    /// Keeps a child shell busy, printing nothing, for the number of seconds
    /// given after it.
    #[cfg(unix)]
    const BUSY_CHILD: &str =
        "sh -c 'end=$(($(date +%s) + $0)); while [ $(date +%s) -lt $end ]; do i=0; \
         while [ $i -lt 20000 ]; do i=$((i+1)); done; done'";

    #[cfg(unix)]
    #[tokio::test]
    async fn test_silent_agent_with_busy_child_is_kept_alive() {
        let script = format!("{BUSY_CHILD} 8; true");
        let result =
            run_with_short_limits(&script, Duration::from_secs(5), Duration::from_secs(60)).await;
        assert!(result.unwrap().status.success());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_busy_agent_is_stopped_at_hard_cap() {
        let script = format!("{BUSY_CHILD} 14; true");
        let err = run_with_short_limits(&script, Duration::from_secs(5), Duration::from_secs(7))
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<AgentRunnerError>(),
            Some(AgentRunnerError::InactivityStuck { .. })
        ));
    }

    #[tokio::test]
    async fn test_line_split_across_polls_is_not_lost() {
        // The line arrives in two halves with several polls in between.
        let backend = NoFinishedEventBackend {
            accumulated: std::sync::Mutex::new(TokenUsage::default()),
        };
        let events_dir = tempfile::tempdir().unwrap();
        let result = run_agent_with_limits(
            sh("printf '1000,5'; sleep 1; printf '00,200\\n'"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
            SilenceLimits {
                poll: Duration::from_millis(100),
                ..SilenceLimits::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(result.token_usage.output_tokens, 500);
    }
}
