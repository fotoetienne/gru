//! Generic agent runner that works with any `AgentBackend` implementation.
//!
//! This module provides `run_agent_with_stream_monitoring`, the backend-agnostic
//! replacement for `run_claude_with_stream_monitoring`. It reads lines from the
//! agent process's stdout, delegates parsing to `AgentBackend::parse_events()`,
//! and passes normalized `AgentEvent` values to the caller's callback.

use crate::agent::{AgentBackend, AgentEvent, TimestampedEventRef, TokenUsage};
use crate::agent_quota::QuotaExhaustion;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::time::{timeout, Duration};

/// Timeout in seconds for each line read from the agent's output stream.
/// Set to 5 minutes to accommodate long-running LLM operations.
pub(crate) const STREAM_TIMEOUT_SECS: u64 = 300;

/// Duration of inactivity before warning the user.
pub(crate) const INACTIVITY_WARNING_SECS: u64 = 300; // 5 minutes

/// Duration of inactivity before considering the task stuck.
pub(crate) const INACTIVITY_STUCK_SECS: u64 = 900; // 15 minutes

/// Exit code returned when a process is terminated by a signal (shell convention).
pub(crate) const EXIT_CODE_SIGNAL_TERMINATED: i32 = 128;

/// Awaited, fallible callback invoked once with the session ID a backend
/// assigned to the current invocation (see `AgentBackend::captured_session_id`).
///
/// Unlike `on_spawn`, this is awaited inline by the stream loop so the write
/// completes before Gru reads further events or returns, even when the child
/// exits immediately. An `Err` aborts the run: the child is killed and the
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

/// Internal CLI contract: exit code returned by `gru do` when the agent
/// stopped because its backend's quota or usage limit is used up. The Minion
/// is left resumable and the backend's pause is recorded in
/// `agent_quota`; Lab requeues the issue for the reset time without counting
/// a failed attempt.
pub(crate) const EXIT_QUOTA_EXHAUSTED: i32 = 4;

/// Number of trailing stderr lines kept for quota detection. Quota messages
/// are printed just before the CLI exits.
const STDERR_TAIL_LINES: usize = 20;

/// Number of consecutive stderr lines joined for quota detection.
const STDERR_QUOTA_WINDOW: usize = 3;

/// How long to wait for the stderr reader after the agent exits. A
/// grandchild that inherited the pipe can keep it open indefinitely.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Classification of inactivity state based on elapsed time since last event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InactivityState {
    /// Activity is within normal bounds.
    Normal,
    /// Inactivity has reached the warning threshold but not the stuck threshold.
    Warning,
    /// Inactivity has reached the stuck threshold — the task should be terminated.
    Stuck,
}

/// Classifies the inactivity state given the elapsed seconds since the last event.
pub(crate) fn classify_inactivity(elapsed_secs: u64) -> InactivityState {
    if elapsed_secs >= INACTIVITY_STUCK_SECS {
        InactivityState::Stuck
    } else if elapsed_secs >= INACTIVITY_WARNING_SECS {
        InactivityState::Warning
    } else {
        InactivityState::Normal
    }
}

/// Errors from the agent runner that indicate the task is stuck or timed out.
///
/// These are typed errors so callers can reliably detect blocked states via
/// `downcast_ref::<AgentRunnerError>()` rather than fragile string matching.
#[derive(Debug)]
pub(crate) enum AgentRunnerError {
    /// The task exceeded its configured maximum timeout (--timeout flag).
    MaxTimeout(Duration),
    /// No activity (no stream events) for INACTIVITY_STUCK_SECS.
    InactivityStuck { minutes: u64 },
    /// No output from the agent process for STREAM_TIMEOUT_SECS.
    StreamTimeout { seconds: u64 },
}

impl std::fmt::Display for AgentRunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentRunnerError::MaxTimeout(d) => {
                write!(f, "Task exceeded maximum timeout of {:?}", d)
            }
            AgentRunnerError::InactivityStuck { minutes } => {
                write!(
                    f,
                    "No activity for {} minutes - task appears stuck",
                    minutes
                )
            }
            AgentRunnerError::StreamTimeout { seconds } => {
                write!(
                    f,
                    "Timeout: agent process hasn't produced output in {} seconds",
                    seconds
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
    /// Set when the agent exited unsuccessfully after reporting (as an
    /// `Error` event or on stderr) that its quota or usage limit is used up.
    /// Always `None` for a successful exit, since CLIs report transient
    /// limits they then recover from.
    pub(crate) quota: Option<QuotaExhaustion>,
}

/// Keeps the more informative of two quota detections: a later one wins
/// unless it lost a reset time the earlier one had.
fn merge_quota(best: &mut Option<QuotaExhaustion>, new: QuotaExhaustion) {
    if best
        .as_ref()
        .map_or(true, |b| new.reset_at.is_some() || b.reset_at.is_none())
    {
        *best = Some(new);
    }
}

/// Forwards the agent's stderr to Gru's own stderr (preserving the previous
/// inherited-stderr behavior) and keeps its last `STDERR_TAIL_LINES`
/// non-empty lines in `tail` for quota detection after the agent exits.
fn spawn_stderr_forwarder<R>(
    stderr: R,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use std::io::Write as _;
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(&buf);
                let _ = err.flush();
            }
            let line = String::from_utf8_lossy(&buf).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    })
}

/// Runs quota detection over a stderr tail. Each line is checked joined with
/// the next `STDERR_QUOTA_WINDOW - 1` lines, so a message the CLI wrapped
/// ("Resets in\n4h18m13s.") still yields its reset time.
fn detect_quota_in_lines(
    backend: &dyn AgentBackend,
    lines: &VecDeque<String>,
) -> Option<QuotaExhaustion> {
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut best = None;
    for i in 0..lines.len() {
        let end = (i + STDERR_QUOTA_WINDOW).min(lines.len());
        if let Some(q) = backend.detect_quota_exhaustion(&lines[i..end].join("\n")) {
            merge_quota(&mut best, q);
        }
    }
    best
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
async fn log_event(dir: &Path, event: &AgentEvent) -> Result<()> {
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
/// `on_spawn` is called synchronously with the child PID immediately after the
/// process is spawned, before stream processing begins. This ensures the PID
/// is recorded before the process can exit.
///
/// `on_session_id` is awaited at most once, as soon as
/// `backend.captured_session_id()` first returns `Some` after parsing a line.
/// If it returns `Err`, the child is killed and the error is returned.
pub(crate) async fn run_agent_with_stream_monitoring<F>(
    mut cmd: TokioCommand,
    backend: &dyn AgentBackend,
    events_dir: &Path,
    timeout_opt: Option<&str>,
    mut output_callback: Option<F>,
    on_spawn: Option<Box<dyn FnOnce(u32) + Send>>,
    mut on_session_id: Option<SessionIdCallback>,
) -> Result<AgentRunResult>
where
    F: FnMut(&AgentEvent),
{
    // Ensure stdout is piped so we can read the agent's event stream.
    // This is defensive — backends should already set this in build_command(),
    // but forcing it here prevents silent failures from misconfigured commands.
    cmd.stdout(std::process::Stdio::piped());
    // Stderr is piped (instead of inherited) so quota messages printed there
    // can be detected; `spawn_stderr_scanner` forwards every byte.
    cmd.stderr(std::process::Stdio::piped());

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
            callback(pid);
        }
    }

    // Get the stdout handle
    let stdout = child
        .stdout
        .take()
        .context("Failed to capture stdout from agent process")?;

    let mut reader = BufReader::new(stdout);

    // Trailing stderr lines (scanned for quota messages after exit) and
    // quota errors seen in `Error` events.
    let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
    let stderr_task = child
        .stderr
        .take()
        .map(|stderr| spawn_stderr_forwarder(stderr, Arc::clone(&stderr_tail)));
    let mut event_quota: Option<QuotaExhaustion> = None;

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
        let mut last_event_time = Instant::now();
        let mut inactivity_warning_shown = false;
        let mut line = String::new();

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

            // Check inactivity - time since last event
            let inactivity = last_event_time.elapsed();

            match classify_inactivity(inactivity.as_secs()) {
                InactivityState::Stuck => {
                    log::error!(
                        "❌ Task appears stuck (no activity for {} minutes)",
                        INACTIVITY_STUCK_SECS / 60
                    );
                    log::info!("📝 Events saved to events.jsonl");
                    return Err(AgentRunnerError::InactivityStuck {
                        minutes: INACTIVITY_STUCK_SECS / 60,
                    }
                    .into());
                }
                InactivityState::Warning if !inactivity_warning_shown => {
                    log::warn!(
                        "⚠️  No activity for {} minutes",
                        INACTIVITY_WARNING_SECS / 60
                    );
                    inactivity_warning_shown = true;
                }
                _ => {}
            }

            // Try to read next line with timeout
            line.clear();
            let bytes_read = timeout(
                Duration::from_secs(STREAM_TIMEOUT_SECS),
                reader.read_line(&mut line),
            )
            .await
            .map_err(|_| -> anyhow::Error {
                AgentRunnerError::StreamTimeout {
                    seconds: STREAM_TIMEOUT_SECS,
                }
                .into()
            })?
            .context("Failed to read line from agent stream")?;

            if bytes_read == 0 {
                // Stream ended normally
                break;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // Any non-empty line counts as activity for inactivity detection.
            // This ensures we don't treat the task as stuck when the backend
            // chooses to skip certain lines (e.g., logs, banners, non-JSON).
            last_event_time = Instant::now();
            inactivity_warning_shown = false;

            // Parse the line through the backend
            let events = backend.parse_events(trimmed);

            for event in events {
                // Log the event to events.jsonl
                log_event(events_dir, &event).await?;

                // The last `Error` event decides: an earlier quota-like
                // error the CLI recovered from must not reclassify a later,
                // unrelated failure.
                if let AgentEvent::Error { ref message } = event {
                    event_quota = backend.detect_quota_exhaustion(message);
                }

                if matches!(event, AgentEvent::Finished { usage: Some(_) }) {
                    got_finished_usage = true;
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
    let status = child.wait().await.context("Failed to wait for child")?;

    if let Some(task) = stderr_task {
        let abort = task.abort_handle();
        if timeout(STDERR_DRAIN_TIMEOUT, task).await.is_err() {
            abort.abort();
        }
    }

    let quota = if status.success() {
        None
    } else {
        let from_stderr = {
            let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
            detect_quota_in_lines(backend, &tail)
        };
        let mut quota = event_quota;
        if let Some(q) = from_stderr {
            merge_quota(&mut quota, q);
        }
        quota
    };

    // Now check if there was a stream error. A CLI that reported its quota
    // and then hung (killed above by stuck/timeout detection) is still a
    // quota stop, not a stuck task that needs a human.
    if let Err(e) = stream_result {
        match quota {
            Some(ref q) => log::warn!(
                "Agent stream ended with an error after reporting a quota limit ({:?}): {:#}",
                q.message,
                e
            ),
            None => return Err(e),
        }
    }

    // Return the exit status and token usage for caller to handle
    Ok(AgentRunResult {
        status,
        token_usage,
        captured_session_id,
        quota,
    })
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
            total.input_tokens += usage.input_tokens;
            total.output_tokens += usage.output_tokens;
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
        let err: anyhow::Error = AgentRunnerError::InactivityStuck { minutes: 15 }.into();
        assert!(is_stuck_or_timeout_error(&err));

        let err: anyhow::Error = AgentRunnerError::StreamTimeout { seconds: 300 }.into();
        assert!(is_stuck_or_timeout_error(&err));

        let err: anyhow::Error = AgentRunnerError::MaxTimeout(Duration::from_secs(600)).into();
        assert!(is_stuck_or_timeout_error(&err));

        let err = anyhow::anyhow!("some other error");
        assert!(!is_stuck_or_timeout_error(&err));
    }

    // --- T8: Inactivity classification tests ---

    #[test]
    fn test_classify_inactivity_normal() {
        assert_eq!(classify_inactivity(0), InactivityState::Normal);
        assert_eq!(classify_inactivity(60), InactivityState::Normal);
        assert_eq!(
            classify_inactivity(INACTIVITY_WARNING_SECS - 1),
            InactivityState::Normal
        );
    }

    #[test]
    fn test_classify_inactivity_warning_at_threshold() {
        assert_eq!(
            classify_inactivity(INACTIVITY_WARNING_SECS),
            InactivityState::Warning
        );
    }

    #[test]
    fn test_classify_inactivity_warning_between_thresholds() {
        let mid = (INACTIVITY_WARNING_SECS + INACTIVITY_STUCK_SECS) / 2;
        assert_eq!(classify_inactivity(mid), InactivityState::Warning);
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS - 1),
            InactivityState::Warning
        );
    }

    #[test]
    fn test_classify_inactivity_stuck_at_threshold() {
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS),
            InactivityState::Stuck
        );
    }

    #[test]
    fn test_classify_inactivity_stuck_above_threshold() {
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS + 100),
            InactivityState::Stuck
        );
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS * 4),
            InactivityState::Stuck
        );
    }

    #[test]
    fn test_classify_inactivity_boundary_between_warning_and_stuck() {
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS - 1),
            InactivityState::Warning
        );
        assert_eq!(
            classify_inactivity(INACTIVITY_STUCK_SECS),
            InactivityState::Stuck
        );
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
    async fn test_stderr_quota_message_sets_quota_on_failure() {
        // agy wraps its quota message across lines on stderr; the reset time
        // must still be extracted.
        let backend = ScriptBackend::new("", false);
        let events_dir = tempfile::tempdir().unwrap();
        let result = run_agent_with_stream_monitoring(
            sh("printf 'ok\\n'; printf '⚠ Individual quota reached. Resets in\\n4h18m13s.\\n' >&2; exit 1"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();
        let quota = result.quota.expect("quota detected");
        let expected = chrono::Utc::now() + chrono::Duration::seconds(4 * 3600 + 18 * 60 + 13);
        let reset = quota.reset_at.expect("reset time");
        assert!((reset - expected).num_seconds().abs() <= 5);
    }

    #[tokio::test]
    async fn test_stderr_held_open_by_grandchild_does_not_hang() {
        // A background process that inherited stderr keeps the pipe open
        // after the agent exits; the runner must stop draining it promptly.
        let backend = ScriptBackend::new("", false);
        let events_dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let result = run_agent_with_stream_monitoring(
            sh("sleep 30 >/dev/null & printf 'usage limit reached\\n' >&2; exit 1"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(result.status.code(), Some(1));
    }

    #[tokio::test]
    async fn test_quota_message_ignored_on_successful_exit() {
        let backend = ScriptBackend::new("", false);
        let events_dir = tempfile::tempdir().unwrap();
        let result = run_agent_with_stream_monitoring(
            sh("printf 'usage limit reached, resets in 5m\\n' >&2; exit 0"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.status.success());
        assert!(result.quota.is_none());
    }

    #[tokio::test]
    async fn test_ordinary_failure_has_no_quota() {
        let backend = ScriptBackend::new("", false);
        let events_dir = tempfile::tempdir().unwrap();
        let result = run_agent_with_stream_monitoring(
            sh("printf 'boom\\n' >&2; exit 1"),
            &backend,
            events_dir.path(),
            None,
            None::<fn(&AgentEvent)>,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.quota.is_none());
    }

    #[test]
    fn test_merge_quota_keeps_reset_time() {
        let with_reset = QuotaExhaustion {
            message: "a".into(),
            reset_at: Some(chrono::Utc::now()),
        };
        let without = QuotaExhaustion {
            message: "b".into(),
            reset_at: None,
        };
        let mut best = None;
        merge_quota(&mut best, with_reset.clone());
        merge_quota(&mut best, without.clone());
        assert_eq!(best, Some(with_reset));
        let mut best = None;
        merge_quota(&mut best, without);
        let later = QuotaExhaustion {
            message: "c".into(),
            reset_at: None,
        };
        merge_quota(&mut best, later.clone());
        assert_eq!(best, Some(later));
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
}
