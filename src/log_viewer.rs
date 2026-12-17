//! Event log viewer for replaying and tailing `events.jsonl`.
//!
//! Provides functionality to replay historical events and follow live events
//! in real-time (poll-based, no external dependencies). Used by `gru logs`,
//! `gru tail`, and the auto-tail feature of `gru do`.

use crate::agent::TimestampedEvent;
use crate::minion_registry::is_process_alive_with_start_time;
use crate::progress::{ProgressConfig, ProgressDisplay};
use anyhow::{Context, Result};
use std::io::{BufRead, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::signal;

/// Poll interval for checking new events in tail mode.
const TAIL_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Why following a worker's events stopped.
pub(crate) enum TailEnd {
    Detached,
    WorkerExited,
}

/// Output mode for tail follow loops. Determines how events are replayed and streamed.
enum TailOutput<'a> {
    /// Formatted output through ProgressDisplay.
    Formatted { progress: &'a ProgressDisplay },
    /// Raw JSONL output to stdout.
    Raw,
}

impl TailOutput<'_> {
    fn replay(&self, events_path: &Path, last_n: Option<usize>) -> Result<u64> {
        match self {
            TailOutput::Formatted { progress } => match last_n {
                Some(n) => replay_last_n_events(events_path, n, progress),
                None => replay_events(events_path, progress),
            },
            TailOutput::Raw => match last_n {
                Some(n) => replay_last_n_events_raw(events_path, n),
                None => replay_events_raw(events_path),
            },
        }
    }

    fn read_new(&self, events_path: &Path, position: u64) -> Result<u64> {
        match self {
            TailOutput::Formatted { progress } => read_new_events(events_path, position, progress),
            TailOutput::Raw => read_new_events_raw(events_path, position),
        }
    }

    fn on_detach(&self) {
        if let TailOutput::Formatted { progress } = self {
            progress.finish_with_message("Detached from minion (worker continues in background)");
        }
    }

    fn on_finish(&self) {
        if let TailOutput::Formatted { progress } = self {
            progress.finish_with_message("Minion has finished");
        }
    }
}

/// A worker process to watch, identified by PID and (optionally) start time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkerProcess {
    pub pid: u32,
    pub start_time: Option<i64>,
}

/// Resolves which `(pid, start_time)` to watch: an explicit `worker` always
/// wins; otherwise the registry entry is used (`state_dir` overrides the
/// registry location for tests).
async fn resolve_worker(
    minion_id: &str,
    worker: Option<WorkerProcess>,
    state_dir: Option<PathBuf>,
) -> (Option<u32>, Option<i64>) {
    if let Some(w) = worker {
        return (Some(w.pid), w.start_time);
    }
    let mid = minion_id.to_string();
    let lookup = move || -> Result<(Option<u32>, Option<i64>)> {
        let reg = crate::minion_registry::MinionRegistry::load(state_dir.as_deref())?;
        Ok(reg
            .get(&mid)
            .map(|info| (info.pid, info.pid_start_time))
            .unwrap_or((None, None)))
    };
    tokio::task::spawn_blocking(lookup)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or((None, None))
}

/// Core follow loop shared by all tail variants.
///
/// Uses `worker` if given; otherwise looks up the PID in the registry (which
/// may later be overwritten with the agent PID). Waits for the events file to
/// appear (up to 30s), replays existing events, then polls for new events until the worker exits
/// or Ctrl+C is pressed.
async fn tail_follow(
    events_path: &Path,
    minion_id: &str,
    last_n: Option<usize>,
    output: &TailOutput<'_>,
    worker: Option<WorkerProcess>,
) -> Result<TailEnd> {
    let (worker_pid, worker_start_time) = resolve_worker(minion_id, worker, None).await;

    // Wait for events file to be created (worker may not have written yet)
    let mut waited = Duration::ZERO;
    let max_wait = Duration::from_secs(30);
    while !events_path.exists() {
        if waited >= max_wait {
            anyhow::bail!(
                "Timed out waiting for events file: {}",
                events_path.display()
            );
        }
        if !is_pid_alive(worker_pid, worker_start_time) {
            anyhow::bail!("Worker exited before creating events file. Check gru.log for details.");
        }
        tokio::time::sleep(TAIL_POLL_INTERVAL).await;
        waited += TAIL_POLL_INTERVAL;
    }

    // Replay existing events
    let mut position = output.replay(events_path, last_n)?;

    // Follow new events with poll-based tailing
    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                output.on_detach();
                return Ok(TailEnd::Detached);
            }
            _ = tokio::time::sleep(TAIL_POLL_INTERVAL) => {
                position = output.read_new(events_path, position)?;

                if !is_pid_alive(worker_pid, worker_start_time) {
                    // Read any final events
                    let _ = output.read_new(events_path, position);
                    output.on_finish();
                    return Ok(TailEnd::WorkerExited);
                }
            }
        }
    }
}

/// Replays all existing events from an events.jsonl file through a ProgressDisplay.
/// Returns the byte position after replay (for subsequent tailing).
pub(crate) fn replay_events(events_path: &Path, progress: &ProgressDisplay) -> Result<u64> {
    let file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line from events.jsonl")?;
        if bytes_read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(te) = serde_json::from_str::<TimestampedEvent>(trimmed) {
            progress.handle_event_with_ts(&te.event, te.ts.as_deref());
        }
    }

    // Get exact file position from the reader
    let position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(position)
}

/// Tails an events.jsonl file, replaying all history then following live events.
///
/// Exits when:
/// - The worker process is no longer alive (`worker` if given, else the PID in
///   the registry)
/// - Ctrl+C is pressed (clean exit, does not affect the worker)
/// - The events file is fully consumed and the minion is done
pub(crate) async fn tail_events(
    events_path: PathBuf,
    minion_id: &str,
    issue_num: &str,
    quiet: bool,
    worker: Option<WorkerProcess>,
) -> Result<TailEnd> {
    let config = ProgressConfig {
        minion_id: minion_id.to_string(),
        issue: issue_num.to_string(),
        quiet,
    };
    let progress = ProgressDisplay::new(config);
    let output = TailOutput::Formatted {
        progress: &progress,
    };
    tail_follow(&events_path, minion_id, None, &output, worker).await
}

/// Reads new events from a file starting at the given byte position.
/// Returns the new byte position after reading.
fn read_new_events(events_path: &Path, position: u64, progress: &ProgressDisplay) -> Result<u64> {
    let mut file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;

    // Check if file has grown
    let metadata = file.metadata().context("Failed to get file metadata")?;
    if metadata.len() <= position {
        return Ok(position);
    }

    file.seek(SeekFrom::Start(position))
        .context("Failed to seek in events file")?;

    let mut reader = std::io::BufReader::new(file);
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line")?;
        if bytes_read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(te) = serde_json::from_str::<TimestampedEvent>(trimmed) {
            progress.handle_event_with_ts(&te.event, te.ts.as_deref());
        }
    }

    let new_position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(new_position)
}

/// Replays the last `n` events from an events.jsonl file through a ProgressDisplay.
/// Returns the byte position after replay (for subsequent tailing).
pub(crate) fn replay_last_n_events(
    events_path: &Path,
    n: usize,
    progress: &ProgressDisplay,
) -> Result<u64> {
    let file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;
    let mut reader = std::io::BufReader::new(file);

    // First pass: collect all events
    let mut events: Vec<TimestampedEvent> = Vec::new();
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line from events.jsonl")?;
        if bytes_read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(te) = serde_json::from_str::<TimestampedEvent>(trimmed) {
            events.push(te);
        }
    }

    // Replay only the last N events
    let start = events.len().saturating_sub(n);
    for te in &events[start..] {
        progress.handle_event_with_ts(&te.event, te.ts.as_deref());
    }

    let position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(position)
}

/// Replays all events from an events.jsonl file as raw JSONL to stdout.
/// Returns the byte position after replay.
pub(crate) fn replay_events_raw(events_path: &Path) -> Result<u64> {
    let file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line from events.jsonl")?;
        if bytes_read == 0 {
            break;
        }
        stdout.write_all(&line_buf)?;
    }

    let position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(position)
}

/// Replays the last N lines from an events.jsonl file as raw JSONL to stdout.
/// Returns the byte position after replay.
pub(crate) fn replay_last_n_events_raw(events_path: &Path, n: usize) -> Result<u64> {
    let file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line from events.jsonl")?;
        if bytes_read == 0 {
            break;
        }
        lines.push(line_buf.clone());
    }

    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let start = lines.len().saturating_sub(n);
    for line in &lines[start..] {
        stdout.write_all(line)?;
    }

    let position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(position)
}

/// Tails an events.jsonl file in raw JSONL mode.
/// Replays history (optionally last N lines) then follows live events.
pub(crate) async fn tail_events_raw(
    events_path: PathBuf,
    minion_id: &str,
    last_n: Option<usize>,
) -> Result<()> {
    let output = TailOutput::Raw;
    tail_follow(&events_path, minion_id, last_n, &output, None).await?;
    Ok(())
}

/// Reads new raw events from a file starting at the given byte position.
fn read_new_events_raw(events_path: &Path, position: u64) -> Result<u64> {
    let mut file = std::fs::File::open(events_path)
        .with_context(|| format!("Failed to open {}", events_path.display()))?;

    let metadata = file.metadata().context("Failed to get file metadata")?;
    if metadata.len() <= position {
        return Ok(position);
    }

    file.seek(SeekFrom::Start(position))
        .context("Failed to seek in events file")?;

    let mut reader = std::io::BufReader::new(file);
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut line_buf)
            .context("Failed to read line")?;
        if bytes_read == 0 {
            break;
        }
        stdout.write_all(&line_buf)?;
    }

    let new_position = reader
        .stream_position()
        .context("Failed to get stream position")?;
    Ok(new_position)
}

/// Tails events with last-N support (formatted mode).
pub(crate) async fn tail_events_last_n(
    events_path: PathBuf,
    minion_id: &str,
    issue_num: &str,
    quiet: bool,
    last_n: Option<usize>,
) -> Result<()> {
    let config = ProgressConfig {
        minion_id: minion_id.to_string(),
        issue: issue_num.to_string(),
        quiet,
    };
    let progress = ProgressDisplay::new(config);
    let output = TailOutput::Formatted {
        progress: &progress,
    };
    tail_follow(&events_path, minion_id, last_n, &output, None).await?;
    Ok(())
}

/// Checks if a worker process is alive using a cached PID and start time.
fn is_pid_alive(pid: Option<u32>, start_time: Option<i64>) -> bool {
    match pid {
        Some(p) => is_process_alive_with_start_time(p, start_time),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;
    use std::io::Write;
    use tempfile::NamedTempFile;

    /// Regression (#998): an explicit worker PID must be watched even if the
    /// registry's `info.pid` is later overwritten with a short-lived agent PID.
    /// With an explicit worker, the registry is never consulted, so tail_follow
    /// must keep running while the worker is alive and stop once it exits.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_tail_follow_watches_explicit_worker_pid() {
        let tmp = NamedTempFile::new().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let worker = WorkerProcess {
            pid: child.id(),
            start_time: crate::minion_registry::get_process_start_time(child.id()),
        };
        let progress = ProgressDisplay::new(ProgressConfig {
            minion_id: "M-nonexistent-998".to_string(),
            issue: "998".to_string(),
            quiet: true,
        });
        let output = TailOutput::Formatted {
            progress: &progress,
        };

        let mut fut = Box::pin(tail_follow(
            tmp.path(),
            "M-nonexistent-998",
            None,
            &output,
            Some(worker),
        ));
        // Still running while the worker is alive.
        assert!(tokio::time::timeout(Duration::from_millis(1500), &mut fut)
            .await
            .is_err());

        child.kill().unwrap();
        child.wait().unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), &mut fut)
            .await
            .expect("tail_follow should stop after worker exits")
            .unwrap();
        assert!(matches!(end, TailEnd::WorkerExited));
    }

    /// Regression (#998): the registry holds a short-lived agent PID that has
    /// already exited; the explicit worker PID must still be the one watched.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_resolve_worker_prefers_explicit_over_registry_agent_pid() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = std::process::Command::new("true").spawn().unwrap();
        let agent_pid = agent.id();
        let agent_start = crate::minion_registry::get_process_start_time(agent_pid);
        agent.wait().unwrap();

        {
            let mut reg = crate::minion_registry::MinionRegistry::load(Some(dir.path())).unwrap();
            let mut info = crate::minion_registry::test_support::minion_info();
            info.pid = Some(agent_pid);
            info.pid_start_time = agent_start;
            reg.register("M998".to_string(), info).unwrap();
        }

        // Without an explicit worker, the (dead) registry agent PID is used.
        let (pid, _) = resolve_worker("M998", None, Some(dir.path().to_path_buf())).await;
        assert_eq!(pid, Some(agent_pid));
        assert!(!is_pid_alive(pid, agent_start));

        // With an explicit live worker, the registry entry is ignored.
        let mut worker = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let w = WorkerProcess {
            pid: worker.id(),
            start_time: crate::minion_registry::get_process_start_time(worker.id()),
        };
        let (pid, start) = resolve_worker("M998", Some(w), Some(dir.path().to_path_buf())).await;
        assert_eq!(pid, Some(w.pid));
        assert!(is_pid_alive(pid, start));
        worker.kill().unwrap();
        worker.wait().unwrap();
    }

    #[test]
    fn test_replay_events_empty_file() {
        let tmp = NamedTempFile::new().unwrap();
        let config = ProgressConfig {
            minion_id: "M001".to_string(),
            issue: "42".to_string(),
            quiet: true,
        };
        let progress = ProgressDisplay::new(config);
        let pos = replay_events(tmp.path(), &progress).unwrap();
        assert_eq!(pos, 0);
    }

    #[test]
    fn test_replay_events_with_events() {
        let mut tmp = NamedTempFile::new().unwrap();
        let event = AgentEvent::Started { usage: None };
        let json = serde_json::to_string(&event).unwrap();
        writeln!(tmp, "{}", json).unwrap();
        writeln!(tmp, "{}", json).unwrap();
        tmp.flush().unwrap();

        let config = ProgressConfig {
            minion_id: "M001".to_string(),
            issue: "42".to_string(),
            quiet: true,
        };
        let progress = ProgressDisplay::new(config);
        let pos = replay_events(tmp.path(), &progress).unwrap();
        // Position should match the actual file size
        let file_len = tmp.as_file().metadata().unwrap().len();
        assert_eq!(pos, file_len);
    }

    #[test]
    fn test_replay_events_skips_invalid_json() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "not json").unwrap();
        let event = AgentEvent::Ping;
        let json = serde_json::to_string(&event).unwrap();
        writeln!(tmp, "{}", json).unwrap();
        tmp.flush().unwrap();

        let config = ProgressConfig {
            minion_id: "M001".to_string(),
            issue: "42".to_string(),
            quiet: true,
        };
        let progress = ProgressDisplay::new(config);
        let pos = replay_events(tmp.path(), &progress).unwrap();
        let file_len = tmp.as_file().metadata().unwrap().len();
        assert_eq!(pos, file_len);
    }

    #[test]
    fn test_read_new_events_no_new_data() {
        let mut tmp = NamedTempFile::new().unwrap();
        let event = AgentEvent::Ping;
        let json = serde_json::to_string(&event).unwrap();
        writeln!(tmp, "{}", json).unwrap();
        tmp.flush().unwrap();

        let file_len = tmp.as_file().metadata().unwrap().len();
        let config = ProgressConfig {
            minion_id: "M001".to_string(),
            issue: "42".to_string(),
            quiet: true,
        };
        let progress = ProgressDisplay::new(config);

        // Position at end of file - should return same position
        let pos = read_new_events(tmp.path(), file_len, &progress).unwrap();
        assert_eq!(pos, file_len);
    }

    #[test]
    fn test_is_pid_alive_none() {
        assert!(!is_pid_alive(None, None));
    }

    #[test]
    fn test_is_pid_alive_current_process() {
        assert!(is_pid_alive(Some(std::process::id()), None));
    }
}
