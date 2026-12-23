use crate::agent_quota::{pause_end, QuotaTarget};
use crate::agent_registry::quota_target;
use crate::agent_runner::{EXIT_ALREADY_RUNNING, EXIT_QUOTA_EXHAUSTED};
use crate::commands::fix::{monitor::ci_refusal, QuestionThread};
use crate::config::{parse_repo_entry_with_hosts, LabConfig, PolicyMode};
use crate::feedback_trust::FeedbackFilter;
use crate::github::{self, list_ready_issues_via_cli};
use crate::labels;
use crate::merge_judge::{self, JudgeAction, JudgeResponse, JudgeState};
use crate::minion_registry::{with_registry, MinionInfo, MinionMode, OrchestrationPhase};
use crate::pr_monitor;
use crate::retry_queue::{RetryKind, RetryQueue};
use crate::tmux::TmuxGuard;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Child;
use tokio::sync::Notify;
use tokio::time::sleep;

/// Prints a timestamped message to stdout in `[HH:MM:SS] <message>` format
/// and copies it (or a blank line) into the lab log file (see [`crate::lab_log`]).
macro_rules! tprintln {
    () => {{
        println!();
        crate::lab_log::record_blank();
    }};
    ($($arg:tt)*) => {{
        let message = format!($($arg)*);
        println!("[{}] {}", chrono::Local::now().format("%H:%M:%S"), message);
        crate::lab_log::record(&message);
    }};
}
pub(crate) use tprintln;

/// Quota waits in a row after which a quota exit counts as an ordinary
/// failure, so a misdetected quota message can't requeue an issue forever.
///
/// The count lives in the retry queue, in memory, so it starts over when
/// `gru lab` restarts. That's fine for the misdetection guard: each wait is
/// at least [`MIN_QUOTA_WAIT_MINS`], so a loop would need the Lab restarted
/// repeatedly to get past the cap. Persisting it on the Minion would also
/// cover that case if it shows up.
const MAX_CONSECUTIVE_QUOTA_WAITS: u32 = 10;

/// Shortest quota wait, in minutes. Guards against reset times parsed too
/// short (e.g. "try again in 30 seconds") turning into a respawn loop.
const MIN_QUOTA_WAIT_MINS: i64 = 5;

/// A run at least this long before its quota exit made real progress, so
/// it restarts the [`MAX_CONSECUTIVE_QUOTA_WAITS`] count. Misdetection loops
/// show up as quick exits right after spawn; a long task on a tight quota
/// window shouldn't be treated as one.
const QUOTA_WAIT_PROGRESS_THRESHOLD: Duration = Duration::from_secs(20 * 60);

/// Quota waits to count before this exit: `previous`, or 0 if the run was
/// long enough to count as progress.
fn quota_waits_before(previous: u32, elapsed: Duration) -> u32 {
    if elapsed >= QUOTA_WAIT_PROGRESS_THRESHOLD {
        0
    } else {
        previous
    }
}

/// How often the lab runs the periodic recovery scan for orphaned in-progress issues.
/// Not user-configurable — this is an implementation cadence, not a config knob.
const RECOVERY_SCAN_INTERVAL: Duration = Duration::from_secs(300);

/// How often the lab sweeps for orphaned `gru:auto-merge` PRs.
/// Not user-configurable — this is an implementation cadence, not a config knob.
const AUTO_MERGE_SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// A child process tracked by the lab, with optional metadata for label restoration.
struct SpawnedChild {
    child: Child,
    /// Set for newly claimed issues so we can restore labels on early exit.
    /// None for resumed minions (they were already in-progress).
    spawn_meta: Option<SpawnMeta>,
    /// Set for `gru resume` children, so a quota exit can lift the
    /// once-per-session resume guard for the Minion (or escalate it).
    resumed_minion: Option<ResumedMinion>,
}

/// The Minion a `gru resume` child is working on.
struct ResumedMinion {
    minion_id: String,
    /// GitHub host of the Minion's repo, for escalation comments.
    host: String,
    /// When the resume was spawned, to tell real progress from a quick
    /// quota exit (see [`QUOTA_WAIT_PROGRESS_THRESHOLD`]).
    spawned_at: Instant,
    /// Set if the resume is for a question that was answered or timed out.
    answer: Option<AnswerResume>,
}

/// What it takes to report a resume for a question, answered or timed out, that
/// fails before its agent runs.
#[derive(Clone)]
struct AnswerResume {
    /// Comment ID of the answer, or of the question if nobody answered in time.
    reply: u64,
    /// Length of the resume's log file before the resume started.
    log_start: u64,
}

/// Metadata needed to restore labels when a spawned process exits early
/// and to enqueue retries for non-early failures.
struct SpawnMeta {
    host: String,
    owner: String,
    repo: String,
    issue_number: u64,
    ready_label: String,
    spawned_at: Instant,
    /// Retry attempt counter — carried through from RetryEntry so the retry
    /// queue can track attempts without depending on the registry.
    retry_attempt: u32,
    /// The agent the child was started with, for quota pauses (see
    /// `agent_quota`).
    quota_target: QuotaTarget,
    /// Consecutive quota waits so far — carried through from RetryEntry.
    quota_waits: u32,
}

/// Tracks auto-recovery resets per issue to detect thrashing loops.
///
/// When the same issue is reset repeatedly within a sliding window, the tracker
/// signals that it should be escalated to `gru:blocked` instead of being reset
/// again. Once an issue is escalated, it is remembered until a recovery scan
/// sees it back in `gru:in-progress` (meaning a human cleared `gru:blocked`
/// and it was picked up again), at which point its history is cleared.
struct RecoveryTracker {
    /// Per-issue timestamps of auto-recovery resets within the tracking window.
    /// Key: `(host_qualified_repo, issue_number)` where `host_qualified_repo`
    /// is `host/owner/repo` — includes the GitHub host so multi-host daemons
    /// cannot collide across hosts with the same `owner/repo` slug.
    resets: HashMap<(String, u64), Vec<Instant>>,
    /// Issues that were escalated to `gru:blocked` by this tracker.
    /// Cleared when the issue re-enters `gru:in-progress` (human intervention).
    /// Keyed by the same canonical `(host/owner/repo, issue_number)` tuple.
    escalated: HashSet<(String, u64)>,
}

impl RecoveryTracker {
    fn new() -> Self {
        Self {
            resets: HashMap::new(),
            escalated: HashSet::new(),
        }
    }

    /// Record a reset for `(repo, issue)` and return the total reset count
    /// within `window`. Timestamps older than `window` are pruned first.
    fn record_reset(&mut self, repo: &str, issue: u64, window: Duration) -> usize {
        let key = (repo.to_string(), issue);
        let entry = self.resets.entry(key).or_default();
        let now = Instant::now();
        if let Some(cutoff) = now.checked_sub(window) {
            entry.retain(|&t| t > cutoff);
        }
        entry.push(now);
        entry.len()
    }

    /// Mark an issue as escalated to `gru:blocked`.
    fn mark_escalated(&mut self, repo: &str, issue: u64) {
        self.escalated.insert((repo.to_string(), issue));
    }

    /// Returns true if this issue was previously escalated by the tracker.
    fn is_escalated(&self, repo: &str, issue: u64) -> bool {
        self.escalated.contains(&(repo.to_string(), issue))
    }

    /// Clear history and escalation state for an issue (human cleared gru:blocked).
    fn clear(&mut self, repo: &str, issue: u64) {
        let key = (repo.to_string(), issue);
        self.resets.remove(&key);
        self.escalated.remove(&key);
    }

    /// Undo the most recently recorded reset for `(repo, issue)`.
    ///
    /// Called when the label-edit that a `record_reset` was paired with fails,
    /// so that a transient GitHub API error does not permanently increment the
    /// counter and cause premature escalation on the next scan.
    fn remove_last_reset(&mut self, repo: &str, issue: u64) {
        let key = (repo.to_string(), issue);
        if let Some(entry) = self.resets.get_mut(&key) {
            entry.pop();
            if entry.is_empty() {
                self.resets.remove(&key);
            }
        }
    }

    /// Remove entries whose entire timestamp history has expired outside `window`.
    /// Also prunes `escalated` entries for issues that have no remaining reset
    /// history (e.g., closed while blocked). Call once per scan.
    fn prune(&mut self, window: Duration) {
        let cutoff = Instant::now().checked_sub(window);
        self.resets.retain(|_, timestamps| {
            if let Some(cutoff) = cutoff {
                timestamps.retain(|&t| t > cutoff);
                !timestamps.is_empty()
            } else {
                true
            }
        });
        // Drop escalated entries whose reset history has fully expired.
        // Uses a local reference to avoid a simultaneous mutable + immutable
        // borrow of `self` through the closure.
        let resets = &self.resets;
        self.escalated.retain(|key| resets.contains_key(key));
    }
}

/// Explicit `--config <path>` the lab daemon was started with, if any.
///
/// Set once near the start of `handle_lab` and read by `spawn_minion`/
/// `spawn_resume` so spawned children set `GRU_CONFIG_PATH`, making them (and
/// any worker they spawn in turn, via env inheritance) resolve agent settings
/// from the same non-default config file lab used, instead of silently
/// falling back to `~/.gru/config.toml`. `None` when lab used the default
/// config path or no config file at all — in that case children already
/// resolve to the same path on their own, so no env var is needed.
static LAB_CONFIG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Returns the `--config` path lab was started with, for setting
/// `GRU_CONFIG_PATH` on spawned children. `None` if `LAB_CONFIG_PATH` was
/// never set (e.g. in tests that don't call `handle_lab`) or was set to `None`.
fn lab_config_path() -> Option<&'static PathBuf> {
    running_lab_config().flatten()
}

/// The `--config` path if this process is a Lab, `Some(None)` if it was started
/// without one: it then uses the default file, whatever `GRU_CONFIG_PATH` says.
pub(crate) fn running_lab_config() -> Option<Option<&'static PathBuf>> {
    LAB_CONFIG_PATH.get().map(Option::as_ref)
}

/// Handles the lab daemon command
pub(crate) async fn handle_lab(
    config_path: Option<PathBuf>,
    repos: Option<Vec<String>>,
    poll_interval: Option<u64>,
    max_slots: Option<usize>,
    no_resume: bool,
    stop_minions: bool,
) -> Result<i32> {
    // Record the explicit --config path (if any) so spawned children can be
    // told to use the same file. Set once, before any spawning happens.
    let _ = LAB_CONFIG_PATH.set(config_path.clone());

    // Load configuration
    let config = if let Some(path) = config_path {
        LabConfig::load(&path)?
    } else {
        let default_path = LabConfig::default_path()?;
        if default_path.exists() {
            LabConfig::load(&default_path)?
        } else if repos.is_none() {
            log::warn!("⚠️  No config file found at {}", default_path.display());
            log::warn!("   Use --repos flag or create a config file");
            log::warn!("");
            log::warn!("Example:");
            log::warn!("  gru lab --repos owner/repo1,owner/repo2 --slots 2");
            log::warn!("");
            anyhow::bail!("No repositories configured");
        } else {
            LabConfig::default()
        }
    };

    // Apply CLI overrides
    let config = config.with_overrides(repos, poll_interval, max_slots);

    // Validate final configuration
    config.validate()?;

    // Rename tmux window for the lab daemon
    let _tmux_guard = TmuxGuard::new("gru:lab");

    // Spawn non-blocking version check in background
    let mut version_rx = crate::version_check::spawn_version_check();

    // Persist lab output to ~/.gru/state/logs/lab.log (issue #986). Failure
    // here only loses the file copy, so warn and keep going.
    let lab_log_path = match open_lab_log(&config.daemon.logs) {
        Ok(path) => Some(path),
        Err(e) => {
            log::warn!("⚠️  Failed to open lab log file: {:#}", e);
            None
        }
    };

    tprintln!("🚀 Starting Gru Lab daemon");
    tprintln!(
        "📋 Monitoring {} repository(ies)",
        config.daemon.repos.len()
    );
    tprintln!("🔄 Poll interval: {}s", config.daemon.poll_interval_secs);
    tprintln!("🎰 Max concurrent slots: {}", config.daemon.max_slots);
    tprintln!("🏷️  Watching for label: {}", config.daemon.label);
    if let Some(path) = &lab_log_path {
        tprintln!("📝 Lab log: {}", path.display());
    }
    tprintln!();

    for line in monitored_repo_lines(&config) {
        tprintln!("{}", line);
    }
    for (spec, entry) in config.repo_override_host_mismatches() {
        log::warn!(
            "⚠️  [repos.\"{}\"] names the same owner/repo as daemon.repos entry '{}' but on a \
             different host, so it won't apply to that repo. Use the same host form as the \
             daemon.repos entry (e.g. [repos.\"{}\"]).",
            spec,
            entry,
            entry
        );
    }

    // Print version notification if already available — never waits.
    crate::version_check::print_if_ready(&mut version_rx);

    tprintln!();
    tprintln!("Press Ctrl-C to stop...");
    tprintln!();

    prune_old_minion_logs(config.daemon.logs.minion_log_retention_days).await;

    // One-time fixup: clear pid/pid_start_time on archived registry entries.
    // Pre-#857 lab versions stamped live PIDs onto archived entries, causing the
    // duplicate-detection path to loop. Idempotent — does nothing on a clean registry.
    match crate::minion_registry::clear_pids_on_archived_entries().await {
        Ok(0) => {}
        Ok(n) => tprintln!("🩹 Cleared stale PIDs on {} archived registry entries", n),
        Err(e) => log::warn!(
            "⚠️  Failed to clear stale PIDs on archived entries: {:#}",
            e
        ),
    }

    // Track child processes for graceful shutdown
    let mut children: Vec<SpawnedChild> = Vec::new();

    // In-memory retry queue for failed/incomplete Minion runs
    let mut retry_queue = RetryQueue::new(
        config.daemon.max_retry_attempts,
        config.daemon.max_retry_backoff_secs,
    );

    // Safety net: track Minion IDs we've already attempted to resume this session
    // to prevent resume loops even if phase updates are missed.
    let mut resumed_this_session: HashSet<String> = HashSet::new();

    // Track the last time we polled each Completed minion for new reviews.
    // Not persisted — resets on daemon restart, which is fine since the cooldown
    // only serves to rate-limit GitHub API calls within a session.
    let mut wake_check_times: WakeCheckTimes = HashMap::new();
    // The same for PRs where GitHub refused to start CI jobs.
    let mut refusal_check_times: WakeCheckTimes = HashMap::new();

    // Recovery scan timer. Uses a single Option<Instant>:
    //   None  → first main-loop iteration (after the initial startup poll): set to
    //           Some(now) to start the 5-minute timer without scanning.
    //   Some  → on later main-loop iterations, scan when elapsed >= RECOVERY_SCAN_INTERVAL,
    //           then reset.
    // Skipping a scan on the first main-loop iteration (after the initial startup poll)
    // avoids false positives while minions re-register after a lab restart.
    let mut last_recovery_scan: Option<Instant> = None;
    let mut recovery_tracker = RecoveryTracker::new();

    // Auto-merge sweep timer — same semantics as last_recovery_scan:
    //   None  → first main-loop iteration after startup: set the timer without
    //           sweeping, so re-registering Minions have time to appear in the
    //           registry before the first sweep runs.
    //   Some  → sweep when AUTO_MERGE_SWEEP_INTERVAL has elapsed, then reset.
    let mut last_auto_merge_sweep: Option<Instant> = None;
    // Merge-judge state for orphaned PRs in repos with a MERGE_POLICY.md,
    // kept across sweeps so the judge is only re-invoked on PR state changes.
    // The sweep runs as a background task (it may wait on LLM judge runs),
    // so the state is handed to the task and returned when it finishes.
    let mut sweep_judge_states: Option<HashMap<String, JudgeState>> = Some(HashMap::new());
    let mut sweep_task: Option<tokio::task::JoinHandle<HashMap<String, JudgeState>>> = None;

    if no_resume {
        tprintln!("⏭️  Auto-resume disabled (--no-resume)");
        tprintln!();
    }

    // Cooperative shutdown flag — set by background signal handlers so that
    // long-running loops (e.g. find_minions_needing_wake) can bail out
    // promptly instead of issuing API calls that will fail during teardown.
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_notify = Arc::new(Notify::new());

    // Background signal handlers that set the flag and wake the main loop.
    // Uses notify_one() so the permit is stored even if no one is waiting yet
    // (e.g. signal arrives during poll_and_spawn). They also trigger the
    // process-wide shutdown signal so in-flight rate-limit sleeps return early.
    {
        let flag = shutdown_flag.clone();
        let notify = shutdown_notify.clone();
        tokio::spawn(async move {
            // First Ctrl-C starts a graceful shutdown. Once tokio installs its
            // SIGINT handler the default "terminate" action never comes back,
            // so keep listening: a second Ctrl-C force-exits. One stream is
            // created up front so a SIGINT arriving between iterations isn't
            // missed (a fresh ctrl_c() only sees signals after it's created).
            let mut sigint = match tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::interrupt(),
            ) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("Failed to register SIGINT handler: {e} — CTRL-C will not trigger graceful shutdown");
                    return;
                }
            };
            loop {
                if sigint.recv().await.is_none() {
                    log::warn!("SIGINT signal stream closed; CTRL-C will no longer be handled");
                    return;
                }
                match classify_interrupt(&flag) {
                    InterruptAction::StartGracefulShutdown => {
                        // Trigger the global first so in-flight rate-limit
                        // sleeps are already cancelled when the main loop wakes.
                        crate::shutdown::request_shutdown();
                        notify.notify_one();
                    }
                    InterruptAction::ForceExit => {
                        tprintln!("\n⚠️  Received second interrupt, exiting immediately");
                        // Bounded so a hung tmux server can't block the exit.
                        crate::tmux::restore_before_exit_bounded(Duration::from_secs(1));
                        std::process::exit(130);
                    }
                }
            }
        });
    }
    {
        let flag = shutdown_flag.clone();
        let notify = shutdown_notify.clone();
        tokio::spawn(async move {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    if sigterm.recv().await.is_some() {
                        flag.store(true, Ordering::Release);
                        crate::shutdown::request_shutdown();
                        notify.notify_one();
                    } else {
                        log::warn!("SIGTERM signal stream closed without receiving SIGTERM; not triggering graceful shutdown");
                    }
                }
                Err(e) => {
                    log::warn!("Failed to register SIGTERM handler: {e} — SIGTERM will not trigger graceful shutdown");
                }
            }
        });
    }

    let mut cleaner = crate::build_output::Cleaner::new(&config);
    cleaner.tick();

    let mut disk_paused = false;
    note_disk_space(&config, &mut disk_paused);

    // Perform initial poll immediately for faster feedback
    if let Err(e) = poll_and_spawn(
        &config,
        &mut children,
        &mut retry_queue,
        no_resume,
        &mut resumed_this_session,
        &mut wake_check_times,
        &mut refusal_check_times,
        &shutdown_flag,
    )
    .await
    {
        log::warn!("⚠️  Initial polling error: {:#}", e);
        log::warn!("   Continuing to poll...");
    }

    // Adaptive backoff state
    let base_interval = config.poll_interval();
    let max_interval = config.poll_interval_max();
    let mut consecutive_idle_cycles: u32 = 0;

    // Compute backoff interval: base * 2^idle_cycles, capped at max.
    let backoff_interval = |cycles: u32| -> Duration {
        let multiplier = 2u32.saturating_pow(cycles);
        std::cmp::min(base_interval.saturating_mul(multiplier), max_interval)
    };

    // Main polling loop
    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            tprintln!();
            tprintln!("🛑 Received shutdown signal, stopping daemon...");
            shutdown_children(&mut children, stop_minions).await;
            break;
        }

        let current_interval = backoff_interval(consecutive_idle_cycles);

        tokio::select! {
            biased;
            _ = shutdown_notify.notified() => {
                // Flag was already set by the background handler; fall through
                // to the top-of-loop check which prints the message and breaks.
                continue;
            }
            _ = sleep(current_interval) => {
                // Clean up finished child processes and enqueue retries for failures
                reap_children(&config, &mut children, &mut retry_queue, &mut resumed_this_session).await;

                cleaner.tick();
                note_disk_space(&config, &mut disk_paused);

                match poll_and_spawn(
                    &config,
                    &mut children,
                    &mut retry_queue,
                    no_resume,
                    &mut resumed_this_session,
                    &mut wake_check_times,
                    &mut refusal_check_times,
                    &shutdown_flag,
                )
                .await
                {
                    Ok(result) if result.spawned > 0 => {
                        let prev = current_interval.as_secs();
                        consecutive_idle_cycles = 0;
                        log::debug!(
                            "Lab poll interval: {}s → {}s (activity detected, spawned {})",
                            prev,
                            base_interval.as_secs(),
                            result.spawned,
                        );
                    }
                    Ok(result) if result.held_back => {
                        // No slots or disk space — reset to base interval so we
                        // pick up new issues promptly once there is some.
                        let prev = current_interval.as_secs();
                        consecutive_idle_cycles = 0;
                        log::debug!(
                            "Lab poll interval: {}s → {}s (no slots or disk space, reset backoff)",
                            prev,
                            base_interval.as_secs(),
                        );
                    }
                    Ok(_) => {
                        let prev = current_interval.as_secs();
                        consecutive_idle_cycles = consecutive_idle_cycles.saturating_add(1);
                        let next = backoff_interval(consecutive_idle_cycles);
                        log::debug!(
                            "Lab poll interval: {}s → {}s (idle for {} cycle{})",
                            prev,
                            next.as_secs(),
                            consecutive_idle_cycles,
                            if consecutive_idle_cycles == 1 { "" } else { "s" },
                        );
                    }
                    Err(e) => {
                        log::warn!("⚠️  Polling error: {:#}", e);
                        log::warn!("   Continuing to poll...");
                    }
                }

                // Log retry queue status when non-empty
                if !retry_queue.is_empty() {
                    log_retry_queue_status(&retry_queue);
                }

                // Check if a signal arrived during poll_and_spawn. Do this before the
                // periodic scans so they don't issue GitHub calls during shutdown.
                if shutdown_flag.load(Ordering::Acquire) {
                    tprintln!();
                    tprintln!("🛑 Received shutdown signal during polling, stopping daemon...");
                    shutdown_children(&mut children, stop_minions).await;
                    break;
                }

                // Periodic recovery scan: reset orphaned gru:in-progress issues.
                // None  → first main-loop iteration after the initial startup poll:
                //         start the timer without scanning so minions can re-register
                //         after a lab restart.
                // Some  → scan when RECOVERY_SCAN_INTERVAL has elapsed, then reset.
                if disk_paused || low_disk(&config) {
                    // Interrupted Minions can't be resumed now. That mustn't
                    // count as a reset, nor right after the pause.
                    last_recovery_scan = None;
                } else if config.daemon.recovery_threshold_mins > 0 {
                    match last_recovery_scan {
                        None => {
                            // First main-loop iteration after the initial startup poll:
                            // start the wall-clock timer without scanning.
                            last_recovery_scan = Some(Instant::now());
                        }
                        Some(t) if t.elapsed() >= RECOVERY_SCAN_INTERVAL => {
                            last_recovery_scan = Some(Instant::now());
                            if let Err(e) = recover_stuck_in_progress_issues(
                                &config,
                                &mut recovery_tracker,
                            )
                            .await
                            {
                                log::warn!("⚠️  Recovery scan error: {:#}", e);
                            }
                        }
                        Some(_) => {}
                    }
                }

                // Periodic auto-merge sweep: queue merges for orphaned auto-merge PRs.
                // Same timer semantics as last_recovery_scan. Skipped if a signal
                // arrived during the recovery scan.
                match last_auto_merge_sweep {
                    _ if shutdown_flag.load(Ordering::Acquire) => {}
                    None => {
                        last_auto_merge_sweep = Some(Instant::now());
                    }
                    Some(t) if t.elapsed() >= AUTO_MERGE_SWEEP_INTERVAL => {
                        // Run the sweep off the scheduling loop so a slow
                        // judge can't stall dispatch, reaping, or shutdown.
                        // Skip this round if the previous sweep is still busy.
                        if sweep_task.as_ref().is_some_and(|t| t.is_finished()) {
                            let task = sweep_task.take().expect("checked above");
                            sweep_judge_states = Some(task.await.unwrap_or_else(|e| {
                                // Loses pending merges and escalations (incl.
                                // failed cancels); make that visible.
                                log::error!(
                                    "❌ Auto-merge sweep task failed; pending merge and escalation \
                                     state was lost: {e}"
                                );
                                HashMap::new()
                            }));
                        }
                        match sweep_judge_states.take() {
                            Some(mut states) => {
                                // Restart the interval only when a sweep
                                // actually starts; while the previous one is
                                // still busy, re-check on the next tick.
                                last_auto_merge_sweep = Some(Instant::now());
                                let sweep_config = config.clone();
                                sweep_task = Some(tokio::spawn(async move {
                                    sweep_orphaned_auto_merge_prs(&sweep_config, &mut states)
                                        .await;
                                    states
                                }));
                            }
                            None => log::debug!(
                                "Auto-merge sweep: previous sweep still running, skipping"
                            ),
                        }
                    }
                    Some(_) => {}
                }

            }
        }
    }

    // Stop an in-flight auto-merge sweep. Aborting drops any running judge
    // subprocess, which is spawned with kill_on_drop.
    if let Some(task) = sweep_task.take() {
        task.abort();
    }
    cleaner.stop().await;

    Ok(0)
}

/// Logs when the Lab stops starting Minions for lack of disk space, and when it
/// goes on. Only a successful check ends the pause.
fn note_disk_space(config: &LabConfig, paused: &mut bool) {
    let shortage = crate::disk_space::shortage(config.daemon.min_free_disk_gb);
    let low = !matches!(shortage, Ok(None));
    match shortage {
        Ok(Some(shortage)) if !*paused => tprintln!(
            "⏸️  Paused for disk space: {shortage}. Starting no Minions until there is more; \
             `gru clean` removes the worktrees of finished Minions"
        ),
        Err(e) if !*paused => tprintln!(
            "⏸️  Paused: can't check free disk space ({e:#}). Starting no Minions until that works"
        ),
        Ok(None) if *paused => tprintln!("▶️  Enough disk space again; starting Minions"),
        _ => {}
    }
    *paused = low;
}

/// Whether the Lab may start no Minion for lack of disk space. Checked again
/// right before each start, since calls to GitHub come in between.
fn low_disk(config: &LabConfig) -> bool {
    crate::disk_space::is_low(config.daemon.min_free_disk_gb)
}

/// Remove finished child processes from the tracking vec.
///
/// On success, clears any pending retry counter for the issue. On non-zero
/// exits, routes through `handle_failed_exit`, which uses the retry queue as
/// a circuit breaker before flagging `gru:blocked`.
async fn reap_children(
    config: &LabConfig,
    children: &mut Vec<SpawnedChild>,
    retry_queue: &mut RetryQueue,
    resumed_this_session: &mut HashSet<String>,
) {
    let mut i = 0;
    while i < children.len() {
        match children[i].child.try_wait() {
            Ok(Some(status)) => {
                log::info!("Minion process exited with status: {}", status);

                if let Some(resumed) = &children[i].resumed_minion {
                    if status.code() == Some(EXIT_QUOTA_EXHAUSTED) {
                        handle_resumed_quota_exit(
                            config,
                            resumed,
                            retry_queue,
                            resumed_this_session,
                        )
                        .await;
                    } else {
                        retry_queue.clear_resume_quota_waits(&resumed.minion_id);
                    }
                    if let Some(answer) = &resumed.answer {
                        handle_answer_resume_exit(resumed, answer, status, retry_queue).await;
                    }
                }

                if let Some(meta) = &children[i].spawn_meta {
                    if status.success() {
                        // Any successful exit clears the retry counter so the next
                        // failure (if any) starts from attempt zero. A clean fast
                        // success is just as valid a "made progress" signal as a
                        // slow one — the early-exit threshold is only relevant to
                        // the failure path.
                        retry_queue.cancel(&meta.host, &meta.owner, &meta.repo, meta.issue_number);
                    } else if shutting_down() {
                        // handle_failed_exit makes several GitHub calls (label
                        // check, label restore, comment). Skip them during
                        // shutdown; the recovery scan resets the orphaned
                        // gru:in-progress issue after the next lab start.
                        log::info!(
                            "Shutdown in progress; skipping failure handling for issue #{}",
                            meta.issue_number
                        );
                    } else {
                        let elapsed = meta.spawned_at.elapsed();
                        handle_failed_exit(meta, status, elapsed, retry_queue).await;
                    }
                }

                children.swap_remove(i);
            }
            Ok(None) => {
                i += 1; // Still running
            }
            Err(e) => {
                log::warn!("Failed to check child process status: {}", e);
                i += 1;
            }
        }
    }
}

/// Handle a non-zero exit from a spawned `gru do` process.
///
/// Non-success exits without a no-retry label route through
/// `RetryQueue::enqueue_failure`. When retries remain, the ready label is
/// restored. When max attempts have been reached, the issue is marked
/// `gru:blocked` instead of being respawned —
/// this is the circuit breaker that prevents the respawn loop in #857.
///
/// `EXIT_ALREADY_RUNNING` (3) short-circuits: if `gru do` detected a duplicate
/// live minion, the issue is definitionally in-flight and the label must not
/// be restored.
async fn handle_failed_exit(
    meta: &SpawnMeta,
    status: std::process::ExitStatus,
    elapsed: Duration,
    retry_queue: &mut RetryQueue,
) {
    // Short-circuit: gru do detected a live duplicate. Don't restore the label
    // — another minion is already working on this issue (or, in the corrupted-
    // registry case, the spawn-time prune will heal it on the next cycle).
    // Either way, restoring would just respawn into the same detection.
    //
    // Note: this path intentionally does not call `enqueue_failure`. A persistent
    // duplicate-detection loop (e.g. a stuck sibling PID that keeps getting
    // detected) will not advance the retry counter and therefore will not trip
    // the circuit breaker. The terminal-entry guards in try_spawn_for_issue and
    // evaluate_existing_minions should prevent this in practice (issue #879);
    // if it ever does recur, the log line below is the signal.
    if status.code() == Some(EXIT_ALREADY_RUNNING) {
        log::warn!(
            "⏭️  gru do for issue #{} exited with EXIT_ALREADY_RUNNING (after {:.1}s) — \
             leaving labels unchanged",
            meta.issue_number,
            elapsed.as_secs_f64()
        );
        return;
    }

    if status.code() == Some(EXIT_QUOTA_EXHAUSTED) {
        let quota_waits = quota_waits_before(meta.quota_waits, elapsed);
        if quota_waits < MAX_CONSECUTIVE_QUOTA_WAITS {
            handle_quota_exit(meta, quota_waits, elapsed, retry_queue).await;
            return;
        }
        // Something keeps reporting a quota error right after every reset
        // (or the detection is wrong). Fall through to the normal failure
        // path so the circuit breaker can eventually flag a human.
        log::warn!(
            "⚠️  Issue #{} hit an agent quota {} times in a row — treating this exit as a failure",
            meta.issue_number,
            quota_waits + 1
        );
    }

    // A worker may have finished or marked the issue as needing human
    // intervention before the process exited. Do not retry those issues.
    let terminal_label = match github::has_any_label_via_cli(
        &meta.host,
        &meta.owner,
        &meta.repo,
        meta.issue_number,
        labels::NO_RETRY,
    )
    .await
    {
        Ok(label) => label,
        Err(e) => {
            // Fail-open: proceed rather than risk leaving the issue stuck in
            // gru:in-progress.
            log::warn!(
                "⚠️  Failed to check labels on issue #{}: {} \
                 — proceeding with retry/restore logic (fail-open)",
                meta.issue_number,
                e
            );
            None
        }
    };

    if let Some(label) = terminal_label {
        log::info!(
            "⏭️  Issue #{} already has {} — removing gru:in-progress only, no retry",
            meta.issue_number,
            label
        );
        if let Err(e) = github::edit_labels_via_cli(
            &meta.host,
            &meta.owner,
            &meta.repo,
            meta.issue_number,
            &[],
            &[labels::IN_PROGRESS],
        )
        .await
        {
            log::warn!(
                "⚠️  Failed to remove gru:in-progress from issue #{}: {}",
                meta.issue_number,
                e
            );
        }
        // Issue already terminal — clear any pending retry state.
        retry_queue.cancel(&meta.host, &meta.owner, &meta.repo, meta.issue_number);
        return;
    }

    let reason = format!("exited with {} after {:.0}s", status, elapsed.as_secs_f64());

    if retry_queue.enqueue_failure(
        &meta.host,
        &meta.owner,
        &meta.repo,
        meta.issue_number,
        meta.retry_attempt,
        &reason,
        None,
        None,
        &meta.ready_label,
    ) {
        // Retry remaining: restore the ready label so the issue is picked up again.
        log::warn!(
            "⚠️  Spawned gru do for issue #{} exited with {} after {:.1}s — \
             restoring label for retry",
            meta.issue_number,
            status,
            elapsed.as_secs_f64()
        );
        if let Err(e) = github::edit_labels_via_cli(
            &meta.host,
            &meta.owner,
            &meta.repo,
            meta.issue_number,
            &[&meta.ready_label],
            &[labels::IN_PROGRESS],
        )
        .await
        {
            log::warn!(
                "⚠️  Failed to restore labels on issue #{}: {} \
                 — issue may need manual label fix",
                meta.issue_number,
                e
            );
        }
    } else {
        // Circuit broken: max retries exhausted. Mark the issue blocked so a human
        // can investigate, and stop the respawn loop. Removing gru:in-progress
        // avoids the "in progress + blocked + no live PID" zombie state.
        log::warn!(
            "🚫 Issue #{} exceeded max retry attempts — flagging gru:blocked",
            meta.issue_number,
        );
        // A quota-paused Minion stays in RunningAgent so it can resume; once
        // the breaker trips it must not be resumed after the reset.
        fail_quota_paused_minions(
            &github::repo_slug(&meta.owner, &meta.repo),
            meta.issue_number,
        )
        .await;
        if let Err(e) = github::edit_labels_via_cli(
            &meta.host,
            &meta.owner,
            &meta.repo,
            meta.issue_number,
            &[labels::BLOCKED],
            &[labels::IN_PROGRESS, labels::DONE, &meta.ready_label],
        )
        .await
        {
            log::warn!(
                "⚠️  Failed to flag gru:blocked on issue #{}: {} \
                 — issue may need manual intervention",
                meta.issue_number,
                e
            );
        }

        let comment = format!(
            "🚫 Gru lab: issue exceeded max retry attempts ({} consecutive failures). \
             Last failure: `{}` after {:.0}s. Marking `{}` so a human can investigate. \
             Clear `{}` and re-add `{}` to retry.",
            meta.retry_attempt + 1,
            status,
            elapsed.as_secs_f64(),
            labels::BLOCKED,
            labels::BLOCKED,
            meta.ready_label,
        );
        if let Err(e) = github::post_comment_via_cli(
            &meta.host,
            &meta.owner,
            &meta.repo,
            meta.issue_number,
            &comment,
        )
        .await
        {
            log::warn!(
                "⚠️  Failed to post blocked comment on issue #{}: {}",
                meta.issue_number,
                e
            );
        }
    }
}

/// Which agent `gru lab` should use for new work in a repo.
#[derive(Debug, PartialEq)]
enum LabAgentChoice<'a> {
    /// Use this agent (the repo's own, or the quota fallback).
    Use(&'a str),
    /// The repo's agent is paused on quota and no usable fallback is set.
    Paused {
        target: QuotaTarget,
        until: DateTime<Utc>,
    },
}

/// Picks the agent for new Lab work: `primary` unless it is paused on quota,
/// then `[agent] quota_fallback` if that one isn't affected (see
/// `agent_quota::fallback_usable`) and its CLI is installed. `pause_end`
/// returns when an agent's pause ends, if paused.
fn choose_lab_agent<'a>(
    config: &'a LabConfig,
    primary: &'a str,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> LabAgentChoice<'a> {
    choose_lab_agent_with(config, primary, pause_end, |name| {
        crate::agent_quota::agent_executable_available(name, Some(config))
    })
}

/// [`choose_lab_agent`] with an injected "is this agent's CLI installed"
/// check, for tests.
fn choose_lab_agent_with<'a>(
    config: &'a LabConfig,
    primary: &'a str,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
    is_available: impl Fn(&str) -> bool,
) -> LabAgentChoice<'a> {
    let target = quota_target(primary, Some(config));
    let Some(until) = pause_end(&target) else {
        return LabAgentChoice::Use(primary);
    };
    if let Some(fallback) = config.agent.quota_fallback.as_deref() {
        let fallback_target = quota_target(fallback, Some(config));
        if crate::agent_quota::fallback_usable(&target, &fallback_target, pause_end) {
            // Claiming with an uninstalled fallback would only fail to
            // spawn and use up retry attempts; wait for the reset instead.
            if is_available(fallback) {
                return LabAgentChoice::Use(fallback);
            }
            log::warn!(
                "Agent '{}' is paused (quota) but fallback agent '{}' isn't installed; \
                 waiting for the reset",
                primary,
                fallback
            );
        }
    }
    LabAgentChoice::Paused { target, until }
}

use crate::retry_queue::instant_for;

/// Handles a resumed Minion (`gru resume`, no retry entry) that exited with
/// `EXIT_QUOTA_EXHAUSTED`, with the same bounds as [`handle_quota_exit`]:
/// it is held for at least [`MIN_QUOTA_WAIT_MINS`], and after
/// [`MAX_CONSECUTIVE_QUOTA_WAITS`] quota exits in a row the Minion is marked
/// Failed and the issue escalated, like the `gru do` path's circuit breaker.
async fn handle_resumed_quota_exit(
    config: &LabConfig,
    resumed: &ResumedMinion,
    retry_queue: &mut RetryQueue,
    resumed_this_session: &mut HashSet<String>,
) {
    let minion_id = resumed.minion_id.as_str();
    if resumed.spawned_at.elapsed() >= QUOTA_WAIT_PROGRESS_THRESHOLD {
        // The run made progress before hitting the quota; start a new count.
        retry_queue.clear_resume_quota_waits(minion_id);
    }
    let mid = minion_id.to_string();
    let info = with_registry(move |registry| Ok(registry.get(&mid).cloned()))
        .await
        .unwrap_or_else(|e| {
            log::warn!("⚠️  Failed to read registry for quota exit: {:#}", e);
            None
        });
    let until = info
        .as_ref()
        .and_then(|i| {
            // The shared pause covers a Minion whose own record failed to save.
            i.quota_pause_end()
                .max(pause_end(&i.current_quota_target(Some(config))))
        })
        .unwrap_or_else(|| Utc::now() + crate::agent_quota::default_pause())
        .max(Utc::now() + chrono::Duration::minutes(MIN_QUOTA_WAIT_MINS));

    let waits = retry_queue.record_resume_quota_wait(minion_id, until);
    if waits > MAX_CONSECUTIVE_QUOTA_WAITS {
        // Something keeps reporting a quota error right after every reset
        // (or the detection is wrong). Leaving the Minion paused would stall
        // the issue silently: it still owns it (see find_quota_paused_owner).
        tprintln!(
            "⚠️  Resumed Minion {} hit an agent quota {} times in a row — marking it failed",
            minion_id,
            waits
        );
        retry_queue.clear_resume_quota_waits(minion_id);
        match &info {
            Some(info) => {
                let reason = format!(
                    "its agent reported an exhausted usage quota {} times in a row",
                    waits
                );
                mark_exhausted_minion(minion_id, info, &resumed.host, &reason).await;
            }
            None => log::warn!(
                "⚠️  Minion {} is no longer in the registry; cannot escalate it",
                minion_id
            ),
        }
        return;
    }
    tprintln!(
        "⏸️  Resumed Minion {} paused: agent quota exhausted; resumes after {}",
        minion_id,
        crate::agent_quota::format_until(until)
    );
    resumed_this_session.remove(minion_id);
}

/// Reports on the issue if a resume for an answered question failed before its
/// agent ran. Later failures are reported by the resume itself.
async fn handle_answer_resume_exit(
    resumed: &ResumedMinion,
    answer: &AnswerResume,
    status: std::process::ExitStatus,
    retry_queue: &mut RetryQueue,
) {
    // Without an exit code, a signal ended it: that isn't the resume's fault,
    // and the next poll starts it again.
    if matches!(
        status.code(),
        None | Some(0 | EXIT_ALREADY_RUNNING | EXIT_QUOTA_EXHAUSTED)
    ) || shutting_down()
    {
        retry_queue.clear_report_hold(&resumed.minion_id);
        return;
    }
    report_unstarted_answer_resume(
        &resumed.minion_id,
        &resumed.host,
        answer,
        &status.to_string(),
        retry_queue,
    )
    .await;
}

/// Comments on the issue of a Minion that is still waiting although a resume
/// for `answer` was started, unless the resume already did. The reason is the
/// error in the resume's log, or else `fallback`. If commenting fails, the next
/// attempt has to wait.
async fn report_unstarted_answer_resume(
    minion_id: &str,
    host: &str,
    answer: &AnswerResume,
    fallback: &str,
    retry_queue: &mut RetryQueue,
) {
    let mid = minion_id.to_string();
    let info = match with_registry(move |registry| Ok(registry.get(&mid).cloned())).await {
        Ok(Some(info)) => info,
        Ok(None) => return,
        Err(e) => {
            log::warn!("⚠️  Failed to read registry for Minion {minion_id}: {e:#}");
            return;
        }
    };
    if info.orchestration_phase != OrchestrationPhase::Waiting
        || info.failed_answer >= Some(answer.reply)
    {
        return;
    }
    let (Some(issue), Some((owner, repo))) = (info.issue, info.repo.split_once('/')) else {
        return;
    };
    let reason = match resume_log_path(minion_id) {
        Ok(path) => tokio::fs::read(path).await.ok().and_then(|log| {
            let start = usize::try_from(answer.log_start).ok()?;
            last_logged_error(&String::from_utf8_lossy(log.get(start..)?))
        }),
        Err(_) => None,
    };
    let reason = reason.unwrap_or_else(|| format!("`gru resume` failed: {fallback}"));
    log::warn!("⚠️  Minion {minion_id} couldn't continue after its question: {reason}");
    let reported = crate::commands::fix::report_unstarted_resume(
        (host, owner, repo),
        issue,
        minion_id,
        answer.reply,
        &reason,
    )
    .await;
    note_report(minion_id, issue, reported, retry_queue);
}

/// Holds a waiting Minion back if commenting about it failed.
fn note_report(minion_id: &str, issue: u64, reported: Result<()>, retry_queue: &mut RetryQueue) {
    match reported {
        Ok(()) => retry_queue.clear_report_hold(minion_id),
        Err(e) => {
            log::warn!("⚠️  Failed to report that on issue #{issue}: {e:#}");
            retry_queue.record_report_failure(minion_id, Utc::now());
        }
    }
}

/// The last error in a worker's log, without env_logger's prefix. An error the
/// process exits with is the last thing it logs, so it reaches to the end.
fn last_logged_error(log: &str) -> Option<String> {
    let start = log.rfind("[ERROR")?;
    let (_, message) = log[start..].split_once("] ")?;
    let message = message.trim();
    (!message.is_empty()).then(|| message.to_string())
}

fn resume_log_name(minion_id: &str) -> String {
    format!("resume-{minion_id}.log")
}

fn resume_log_path(minion_id: &str) -> Result<PathBuf> {
    let dir = crate::lab_log::logs_dir().context("Failed to determine log directory")?;
    Ok(dir.join(resume_log_name(minion_id)))
}

/// Marks every Minion on `issue` still parked on a quota pause as Failed, so
/// `resume_interrupted_minions` won't pick it up again once the issue has
/// been handed to a human.
async fn fail_quota_paused_minions(repo_full: &str, issue: u64) {
    let repo = repo_full.to_string();
    let result = with_registry(move |registry| {
        let ids = quota_paused_minion_ids(&registry.find_by_issue(&repo, issue));
        for id in &ids {
            registry.update(id, |info| {
                info.set_phase(OrchestrationPhase::Failed);
            })?;
        }
        Ok(ids)
    })
    .await;
    match result {
        Ok(ids) if !ids.is_empty() => {
            log::info!("Marked quota-paused Minion(s) {} as failed", ids.join(", "))
        }
        Ok(_) => {}
        Err(e) => log::warn!(
            "⚠️  Failed to mark quota-paused Minions for issue #{} as failed: {:#}",
            issue,
            e
        ),
    }
}

/// Non-terminal Minions with a recorded quota pause.
fn quota_paused_minion_ids(minions: &[(String, MinionInfo)]) -> Vec<String> {
    minions
        .iter()
        .filter(|(_, info)| {
            info.quota_paused_until.is_some() && !info.orchestration_phase.is_terminal()
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// The agent whose pause a requeued issue waits for, and when that ends.
/// `recorded` is the pause the worker saved on its Minion (entries from older
/// versions name no agent); `spawned` is the agent Lab started. If the Minion
/// waits for several agents, the one paused longest is returned.
fn quota_exit_wait(
    recorded: Option<(DateTime<Utc>, Vec<QuotaTarget>)>,
    spawned: &QuotaTarget,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> (QuotaTarget, Option<DateTime<Utc>>) {
    let (recorded_until, targets) = match recorded {
        Some((until, targets)) => (Some(until), targets),
        None => (None, Vec::new()),
    };
    let target = targets
        .into_iter()
        .max_by_key(&pause_end)
        .unwrap_or_else(|| spawned.clone());
    let until = recorded_until.max(pause_end(&target));
    (target, until)
}

/// Handles a `gru do` child that exited with `EXIT_QUOTA_EXHAUSTED`.
///
/// Requeues the issue for the quota reset without counting a retry attempt
/// (so it can never reach `gru:blocked` this way) and restores the ready
/// label. The Minion stays resumable, so the requeued `gru do` picks up the
/// same worktree and session.
/// `quota_waits` is the count of consecutive waits before this one (already
/// reset if the run made progress).
async fn handle_quota_exit(
    meta: &SpawnMeta,
    quota_waits: u32,
    elapsed: Duration,
    retry_queue: &mut RetryQueue,
) {
    // Prefer what the worker recorded on the Minion: its own agent and
    // pause end. Fall back to the shared pause for the agent lab spawned.
    let repo_full = github::repo_slug(&meta.owner, &meta.repo);
    let issue = meta.issue_number;
    let recorded = with_registry(move |registry| {
        Ok(registry
            .find_by_issue(&repo_full, issue)
            .into_iter()
            .filter(|(_, info)| !info.orchestration_phase.is_terminal())
            // An entry whose checkout is gone can't resume, so its pause must
            // not delay (or pick the backend for) the retry.
            .filter(|(_, info)| info.has_resumable_dir())
            .filter_map(|(_, info)| {
                info.quota_paused_until
                    .map(|until| (until, info.quota_targets))
            })
            .filter(|(until, _)| *until > Utc::now())
            .max_by_key(|(until, _)| *until))
    })
    .await
    .unwrap_or_else(|e| {
        log::warn!("⚠️  Failed to read registry for quota exit: {:#}", e);
        None
    });
    let (target, until) = quota_exit_wait(recorded, &meta.quota_target, pause_end);
    let until = until.unwrap_or_else(|| Utc::now() + crate::agent_quota::default_pause());
    let until = until.max(Utc::now() + chrono::Duration::minutes(MIN_QUOTA_WAIT_MINS));

    tprintln!(
        "⏸️  Issue #{} paused after {:.0}s: agent {} quota exhausted; requeued for {} \
         (retry attempts unchanged)",
        meta.issue_number,
        elapsed.as_secs_f64(),
        target,
        crate::agent_quota::format_until(until)
    );

    retry_queue.enqueue_quota_wait(
        &meta.host,
        &meta.owner,
        &meta.repo,
        meta.issue_number,
        meta.retry_attempt,
        quota_waits,
        until,
        &target,
        &format!("agent {} quota exhausted", target),
        &meta.ready_label,
    );

    if let Err(e) = github::edit_labels_via_cli(
        &meta.host,
        &meta.owner,
        &meta.repo,
        meta.issue_number,
        &[&meta.ready_label],
        &[labels::IN_PROGRESS],
    )
    .await
    {
        log::warn!(
            "⚠️  Failed to restore labels on issue #{}: {} \
             — issue may need manual label fix",
            meta.issue_number,
            e
        );
    }
}

/// Handle child processes on lab shutdown.
///
/// When `stop_minions` is false (default), detaches from running children and lets them
/// continue independently. When `stop_minions` is true, sends SIGTERM then SIGKILL.
async fn shutdown_children(children: &mut [SpawnedChild], stop_minions: bool) {
    if children.is_empty() {
        return;
    }

    // Reap already-exited children first for an accurate running count
    let mut running_pids = Vec::new();
    for sc in children.iter_mut() {
        match sc.child.try_wait() {
            Ok(Some(status)) => {
                log::info!("Minion process already exited with status: {}", status);
            }
            Ok(None) => {
                if let Some(pid) = sc.child.id() {
                    running_pids.push(pid);
                }
            }
            Err(e) => {
                log::warn!("Failed to check child process status: {}", e);
            }
        }
    }

    if running_pids.is_empty() {
        tprintln!("No running Minion processes.");
        return;
    }

    if !stop_minions {
        // Default: detach from children, let them continue running independently
        tprintln!(
            "👋 {} Minion(s) still running — they will continue independently.",
            running_pids.len()
        );
        tprintln!("   Use `gru status` to check on them, or `gru stop <id>` to stop one.");
        return;
    }

    // --stop-minions: kill all children
    tprintln!(
        "🔪 Signaling {} running Minion(s) to shut down...",
        running_pids.len()
    );

    // Send SIGTERM to all still-running children
    for pid in &running_pids {
        #[cfg(unix)]
        {
            // SAFETY: kill with SIGTERM is safe - it requests graceful termination.
            // The PID is valid because we just obtained it from the child handle.
            unsafe {
                libc::kill(*pid as i32, libc::SIGTERM);
            }
        }
    }

    // Wait up to 5 seconds for graceful shutdown, polling every 100ms
    tprintln!("⏳ Waiting for Minions to exit...");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let all_exited = children
            .iter_mut()
            .all(|sc| matches!(sc.child.try_wait(), Ok(Some(_))));
        if all_exited {
            tprintln!("All Minions exited gracefully.");
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }

    // Force-kill any remaining processes and reap to avoid zombies
    for sc in children.iter_mut() {
        match sc.child.try_wait() {
            Ok(Some(_)) => {} // Already exited
            _ => {
                log::warn!("Force-killing Minion process that didn't exit gracefully");
                let _ = sc.child.kill().await;
                // Reap the child process to avoid leaving a zombie
                let _ = sc.child.wait().await;
            }
        }
    }
}

/// Information about a resumable minion found in the registry
struct ResumableMinion {
    minion_id: String,
    info: MinionInfo,
}

/// Build the set of `owner/repo` strings that this Lab instance monitors.
fn configured_repos(config: &LabConfig) -> HashSet<String> {
    config
        .daemon
        .repos
        .iter()
        .filter_map(|spec| {
            let (_host, owner, repo) = parse_repo_entry_with_hosts(spec, &config.github_hosts)?;
            Some(github::repo_slug(&owner, &repo))
        })
        .collect()
}

/// Resolve the host for a given `owner/repo` from the Lab config.
/// Returns `None` if the repo is not in the config.
fn host_for_repo(config: &LabConfig, owner_repo: &str) -> Option<String> {
    for spec in &config.daemon.repos {
        if let Some((host, owner, repo)) = parse_repo_entry_with_hosts(spec, &config.github_hosts) {
            if github::repo_slug(&owner, &repo) == owner_repo {
                return Some(host);
            }
        }
    }
    None
}

/// Minimum time between GitHub API calls for the review wake-up scan per minion.
const WAKE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Cooldown for PRs closed without merging; these rarely reopen. A closed-then-reopened
/// PR may therefore go unnoticed for up to this long (accepted tradeoff).
const CLOSED_PR_WAKE_COOLDOWN: Duration = Duration::from_secs(3 * 60 * 60);

/// In-memory wake-scan state keyed by `(repo, pr_number)`: last poll time and the
/// cooldown that applies to it (long for closed-unmerged PRs).
type WakeCheckTimes = HashMap<(String, String), (DateTime<Utc>, Duration)>;

/// Returns the IDs of Completed minions eligible for a review wake-up check.
///
/// A candidate must:
/// - Be in the `Completed` phase (this also implicitly prevents double-flip: a minion
///   already flipped to `MonitoringPr` will no longer match `== Completed`)
/// - Have a PR number (no point polling if there's no PR)
/// - Be the newest entry for its `(repo, pr_number)` and not have `pr_merged` set on any entry
/// - Not exceed `max_attempts` (bounded autonomy)
/// - Have a PR monitoring lifecycle (only "do"/"fix" commands; see `MinionInfo::has_pr_monitoring_lifecycle`)
/// - Not be a `--no-watch` minion (fire-and-forget minions skip PR monitoring on resume)
/// - Not be waiting on an agent quota pause (its monitor exited during the
///   pause); waking it before the reset would charge an attempt for a run
///   that can't respond to anything
pub(crate) fn find_wake_candidates(
    minions: &[(String, MinionInfo)],
    max_attempts: u32,
) -> Vec<String> {
    let now = Utc::now();
    // Group every entry with a PR by (repo, pr_number) and take the newest, so an
    // older sibling is never woken in place of a newest entry that is ineligible
    // (no_watch, live phase, quota pause, ...). A merged flag on any entry wins.
    let mut newest: HashMap<(&str, &str), &(String, MinionInfo)> = HashMap::new();
    let mut merged: HashSet<(&str, &str)> = HashSet::new();
    let mut order: Vec<(&str, &str)> = Vec::new();
    for entry in minions {
        let Some(pr) = entry.1.pr.as_deref() else {
            continue;
        };
        let key = (entry.1.repo.as_str(), pr);
        if entry.1.pr_merged {
            merged.insert(key);
        }
        // One-shot entries (e.g. a self-review's `gru review`) never own PR
        // monitoring; they must not displace the do/fix owner as "newest".
        if !entry.1.has_pr_monitoring_lifecycle() {
            continue;
        }
        match newest.get(&key) {
            Some(prev) if (prev.1.started_at, &prev.0) >= (entry.1.started_at, &entry.0) => {}
            Some(_) => {
                newest.insert(key, entry);
            }
            None => {
                order.push(key);
                newest.insert(key, entry);
            }
        }
    }
    order
        .iter()
        .filter(|k| !merged.contains(*k))
        .map(|k| newest[k])
        .filter(|(_id, info)| {
            info.orchestration_phase == OrchestrationPhase::Completed
                && info.attempt_count < max_attempts
                && !info.no_watch
                && !matches!(info.quota_pause_end(), Some(until) if until > now)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Whether a Completed Minion's monitor exited during a quota pause that has
/// since ended (`monitor_pr_phase` clears the field when monitoring restarts).
fn quota_wait_over(info: &MinionInfo, now: DateTime<Utc>) -> bool {
    matches!(info.quota_pause_end(), Some(until) if until <= now)
}

/// Returns true if a Completed minion should be woken up based on PR and review state.
///
/// Conditions (any of the following, when `pr_open` is true):
/// - `unaddressed_reviews > 0`: there are new external reviews to address
/// - `has_merge_conflict`: GitHub reports the PR has merge conflicts (`mergeable == false`)
///
/// Note: cooldown rate-limiting is enforced separately via `within_wake_cooldown` before
/// any GitHub API calls are made. This function encapsulates only the per-minion wake
/// decision after PR info is fetched, keeping it a simple testable predicate.
pub(crate) fn should_wake_minion(
    pr_open: bool,
    unaddressed_reviews: usize,
    has_merge_conflict: bool,
) -> bool {
    pr_open && (unaddressed_reviews > 0 || has_merge_conflict)
}

/// Returns true if a minion is still within the wake cooldown window.
///
/// Used to rate-limit GitHub API calls per minion. `last_check` defaults to
/// `DateTime::UNIX_EPOCH` for minions that have never been checked.
pub(crate) fn within_wake_cooldown(
    last_check: DateTime<Utc>,
    now: DateTime<Utc>,
    cooldown: Duration,
) -> bool {
    let elapsed = now
        .signed_duration_since(last_check)
        .to_std()
        .unwrap_or(Duration::ZERO);
    elapsed < cooldown
}

/// A wake was needed but the Minion has no checkout to resume in. Hold the PR
/// with `gru:needs-human-review` (cancelling any pending auto-merge) so the
/// auto-merge sweep can't merge it with the feedback unaddressed.
///
/// `snapshot` is the head/base captured before the wake data was read, so an
/// escalation about an outdated head is dropped. `checked_at` is when that data
/// was read: once the hold is confirmed, the minion's review cursor advances to
/// it, so clearing the hold releases that feedback instead of re-escalating it
/// (reviews submitted later still count).
///
/// When the hold is already in place nothing is re-posted, but the merge
/// cancellation is retried (idempotent) in case an earlier attempt failed.
async fn hold_unwakeable_pr(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    minion_id: &str,
    snapshot: Option<(String, String)>,
    checked_at: DateTime<Utc>,
) {
    let already_held =
        match merge_judge::has_needs_human_review_label(host, owner, repo, pr_number).await {
            Ok(held) => held,
            Err(e) => {
                log::warn!("Could not read hold label for PR #{pr_number}: {e:#}");
                false
            }
        };
    if already_held {
        if let Err(e) = merge_judge::cancel_github_merge(host, owner, repo, pr_number).await {
            log::warn!("Failed to cancel auto-merge for held PR #{pr_number}: {e:#}");
        }
        return;
    }
    let response = JudgeResponse {
        confidence: 100,
        action: JudgeAction::Escalate,
        reasoning: format!(
            "{minion_id} has unaddressed review feedback or conflicts on this PR, but its \
             checkout was removed, so it cannot be woken. A human needs to take over."
        ),
        policy_rule: None,
        policy_applied: false,
    };
    let (head, base) = match snapshot {
        Some((h, b)) => (Some(h), Some(b)),
        None => (None, None),
    };
    let mut state = JudgeState::new();
    merge_judge::escalate_pr_at(
        host,
        owner,
        repo,
        pr_number,
        head,
        base,
        &response,
        Some(minion_id),
        &mut state,
    )
    .await;
    if matches!(
        merge_judge::has_needs_human_review_label(host, owner, repo, pr_number).await,
        Ok(true)
    ) {
        let mid = minion_id.to_string();
        if let Err(e) = with_registry(move |reg| {
            reg.update(&mid, |i| i.last_review_check_time = Some(checked_at))
        })
        .await
        {
            log::warn!("Failed to advance review cursor for {minion_id}: {e:#}");
        }
    }
}

/// What a scan found out about a Minion's question on its PR.
#[derive(Clone, Copy)]
enum PrAnswer {
    /// A maintainer replied, with this comment.
    Reply(u64),
    /// Nobody answered the question, which is this comment, in time.
    TimedOut(u64),
    /// The question's comment is gone. The monitor deals with that.
    QuestionGone,
}

/// Looks for a maintainer's reply to a Minion's question on its PR, and whether
/// the question is older than `timeout` without one. `None` also if the comments
/// can't be read; the next scan tries again.
async fn find_pr_answer(
    repo: (&str, &str, &str),
    pr_number: &str,
    minion_id: &str,
    question: &crate::minion_registry::PrQuestion,
    timeout: Option<Duration>,
) -> Option<PrAnswer> {
    let failed = question.failed_answer;
    let pr = pr_number.parse().ok()?;
    match crate::commands::fix::Replies::fetch_on_pr(repo, pr, minion_id, question).await {
        // Zero: reported already, see `report_expired_answer`.
        Ok(None) => (failed != Some(0)).then_some(PrAnswer::QuestionGone),
        Ok(Some(replies)) => replies
            .latest_answer(failed)
            .map(PrAnswer::Reply)
            .or_else(|| {
                let question = replies.timed_out(failed, timeout, Utc::now())?;
                Some(PrAnswer::TimedOut(question))
            }),
        Err(e) => {
            log::warn!("⚠️  Failed to check for an answer to {minion_id}: {e:#}");
            None
        }
    }
}

/// Says on the PR that a Minion can't continue after `answer` because its
/// `--timeout` deadline has passed.
async fn report_expired_answer(
    repo: (&str, &str, &str),
    pr_number: &str,
    minion_id: &str,
    answer: PrAnswer,
) {
    let what = match answer {
        PrAnswer::TimedOut(_) => "got no answer in time",
        PrAnswer::Reply(_) | PrAnswer::QuestionGone => "was answered",
    };
    tprintln!(
        "⏰ {minion_id}: its question on PR #{pr_number} {what}, but its timeout_deadline \
         has passed. Run `gru resume {minion_id} --timeout <duration>`."
    );
    let Ok(pr) = pr_number.parse() else { return };
    // Without the question's comment there is no reply to name; zero keeps this
    // from being reported again.
    let reply = match answer {
        PrAnswer::Reply(id) | PrAnswer::TimedOut(id) => id,
        PrAnswer::QuestionGone => 0,
    };
    let reported = crate::commands::fix::report_expired_on_pr(repo, pr, minion_id, reply).await;
    if let Err(e) = reported {
        log::warn!("⚠️  Failed to report the deadline of {minion_id} on PR #{pr_number}: {e:#}");
    }
}

/// Finishes a Minion's question on its PR if no monitor could: drops it if the PR
/// was merged or closed meanwhile, and removes a leftover `gru:waiting`. If that
/// fails, a later scan tries again.
async fn settle_pr_question(
    repo: (&str, &str, &str),
    pr_number: &str,
    minion_id: &str,
    info: &MinionInfo,
    pr_open: bool,
) {
    if info.pr_question.is_some() && pr_open {
        return;
    }
    if info.pr_question.is_none() && !info.waiting_label_left {
        return;
    }
    let settle = async {
        // First, so a failure below is not forgotten.
        let mid = minion_id.to_string();
        with_registry(move |reg| {
            reg.update(&mid, |info| {
                info.pr_question = None;
                info.waiting_label_left = true;
            })
        })
        .await?;
        let (host, owner, name) = repo;
        pr_monitor::set_waiting_label(host, owner, name, pr_number, false).await?;
        let mid = minion_id.to_string();
        with_registry(move |reg| reg.update(&mid, |info| info.waiting_label_left = false)).await
    };
    if let Err(e) = settle.await {
        log::warn!("⚠️  Failed to end the question of {minion_id} on PR #{pr_number}: {e:#}");
    }
}

/// Looks at the PRs of Minions without a running monitor where GitHub refused to
/// start CI jobs over billing ([`MinionInfo::ci_refusal`]): retries what is missing
/// of the report, and unblocks the PR and the issue once the checks pass. If they
/// really fail, that is recorded for [`find_minions_needing_wake`].
///
/// No agent runs for this, so it doesn't matter whether the Minion could be resumed
/// (attempt limit, quota pause, `--no-resume`).
async fn reconcile_refused_ci(
    config: &LabConfig,
    check_times: &mut WakeCheckTimes,
    shutdown_flag: &AtomicBool,
) -> Result<()> {
    let repos = configured_repos(config);
    let minions = with_registry(|reg| Ok(reg.list())).await?;
    for (minion_id, info) in minions {
        if shutdown_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        let (Some(refusal), Some(pr)) = (&info.ci_refusal, &info.pr) else {
            continue;
        };
        // A failed one's PR is blocked for another reason too, and needs a person.
        if info.orchestration_phase == OrchestrationPhase::Failed
            || info.is_running()
            || crate::minion_lock::is_held(&minion_id)
            || !repos.contains(&info.repo)
        {
            continue;
        }
        let (Some(host), Some((owner, name))) =
            (host_for_repo(config, &info.repo), info.repo.split_once('/'))
        else {
            continue;
        };
        let key = (info.repo.clone(), pr.clone());
        let last = check_times.get(&key).copied();
        if last.is_some_and(|(at, cooldown)| within_wake_cooldown(at, Utc::now(), cooldown)) {
            continue;
        }
        let repo = (&*host, owner, name);
        let settled =
            ci_refusal::settle_unmonitored(repo, pr, info.issue, &minion_id, refusal).await;
        let cooldown = match settled {
            Ok(true) => CLOSED_PR_WAKE_COOLDOWN,
            Ok(false) => WAKE_COOLDOWN,
            Err(e) => {
                log::warn!(
                    "⚠️  Failed to settle refused CI jobs of {minion_id} on PR #{pr}: {e:#}"
                );
                WAKE_COOLDOWN
            }
        };
        check_times.insert(key, (Utc::now(), cooldown));
    }
    Ok(())
}

/// Scan Completed minions for open PRs with new external reviews, merge conflicts,
/// an answer to their question (or none in time), or failed CI that GitHub had refused
/// to run before,
/// and flip them back to `MonitoringPr` so the resume chain picks them up.
///
/// `wake_check_times` is an in-memory map of (repo, pr_number) → last GitHub API poll time,
/// used to enforce `WAKE_COOLDOWN` across poll cycles without persisting to disk.
async fn find_minions_needing_wake(
    config: &LabConfig,
    max_attempts: u32,
    wake_check_times: &mut WakeCheckTimes,
    resumed_this_session: &mut HashSet<String>,
    shutdown_flag: &AtomicBool,
) -> Result<()> {
    let repos = configured_repos(config);

    let all_minions: Vec<(String, MinionInfo)> = with_registry(|reg| Ok(reg.list())).await?;

    let candidate_ids = find_wake_candidates(&all_minions, max_attempts);
    if candidate_ids.is_empty() {
        return Ok(());
    }

    for minion_id in candidate_ids {
        if shutdown_flag.load(Ordering::Acquire) {
            log::debug!("Shutdown requested, aborting review wake scan");
            return Ok(());
        }

        let info = match all_minions.iter().find(|(id, _)| id == &minion_id) {
            Some((_, info)) => info.clone(),
            None => continue,
        };

        if !repos.contains(&info.repo) {
            continue;
        }

        // NOTE: we intentionally do NOT check `resumed_this_session` here.
        // That set guards the resume chain (active-phase minions) from being
        // resumed twice in one session. Completed minions are never inserted
        // into it by the resume chain, so the guard would be a no-op for
        // first-time wake-ups. More critically, a minion that was resumed
        // earlier in the session, completed its work, and then received new
        // reviews would be incorrectly blocked from a second wake-up.
        // The resume chain's own `resumed_this_session.remove()` below handles
        // clearing the entry after the phase flip.

        let pr_key = match &info.pr {
            Some(p) => (info.repo.clone(), p.clone()),
            None => continue,
        };
        let (last_check, cooldown) = wake_check_times
            .get(&pr_key)
            .copied()
            .unwrap_or((DateTime::UNIX_EPOCH, WAKE_COOLDOWN));

        // Skip if the cooldown window hasn't elapsed (avoids burning GitHub API quota).
        let now = Utc::now();
        if within_wake_cooldown(last_check, now, cooldown) {
            let elapsed = now
                .signed_duration_since(last_check)
                .to_std()
                .unwrap_or(Duration::ZERO);
            log::debug!(
                "Skipping wake check for {} (cooldown: {:.0?} remaining)",
                minion_id,
                cooldown.saturating_sub(elapsed)
            );
            continue;
        }

        let pr_number = match &info.pr {
            Some(p) => p.clone(),
            None => continue,
        };

        let host = match host_for_repo(config, &info.repo) {
            Some(h) => h,
            None => continue,
        };

        let (owner, repo_name) = match info.repo.split_once('/') {
            Some((o, r)) => (o.to_string(), r.to_string()),
            None => continue,
        };

        // Record the check time immediately so the cooldown applies even when API calls
        // fail — prevents hammering the GitHub API during transient outages.
        wake_check_times.insert(pr_key.clone(), (Utc::now(), WAKE_COOLDOWN));

        // Captured before the wake data is read: if a human pushes afterwards,
        // an escalation built from that data must not label the new head. Only
        // needed (one extra call) when the checkout is gone.
        let checked_at = Utc::now();
        let hold_snapshot = if info.has_resumable_dir() {
            None
        } else {
            merge_judge::fetch_head_and_base(&host, &owner, &repo_name, &pr_number)
                .await
                .ok()
        };

        // One GraphQL call for PR state and reviews (REST fallback inside).
        let (wake_state, reviews) =
            match pr_monitor::get_wake_scan_data(&host, &owner, &repo_name, &pr_number).await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!(
                        "Failed to get PR info for {} (PR #{}): {}",
                        minion_id,
                        pr_number,
                        e
                    );
                    continue;
                }
            };

        let repo = (&*host, &*owner, &*repo_name);
        settle_pr_question(repo, &pr_number, &minion_id, &info, wake_state.is_open()).await;
        // GitHub had refused to run CI over billing, and now that it ran, it failed
        // (see `reconcile_refused_ci`).
        let ci_failed = info.ci_refusal.as_ref().is_some_and(|r| r.failed)
            && info.has_resumable_dir()
            && !info.deadline_passed();
        let mergeable = match wake_state {
            pr_monitor::PrWakeState::Open { mergeable } => mergeable,
            pr_monitor::PrWakeState::Merged => {
                // Persist so this PR is never polled again, even across restarts.
                let repo_key = info.repo.clone();
                let pr_key_num = pr_number.clone();
                if let Err(e) =
                    with_registry(move |reg| reg.mark_pr_merged(&repo_key, &pr_key_num)).await
                {
                    log::warn!("Failed to persist pr_merged for PR #{}: {}", pr_number, e);
                }
                log::debug!("PR #{} is merged; no longer polling", pr_number);
                continue;
            }
            pr_monitor::PrWakeState::Closed => {
                wake_check_times.insert(pr_key.clone(), (Utc::now(), CLOSED_PR_WAKE_COOLDOWN));
                log::debug!(
                    "Skipping {} — PR #{} is closed (unmerged); long cooldown applied",
                    minion_id,
                    pr_number
                );
                continue;
            }
        };
        let has_merge_conflict = mergeable == Some(false);

        // A Minion with an open question on the PR handles nothing else there
        // until it has the answer, or has waited long enough.
        let answer = match &info.pr_question {
            Some(q) => {
                let repo = (&*host, &*owner, &*repo_name);
                // The woken monitor decides by its own config. If that said
                // otherwise, the Minion would be woken in vain until it has no
                // attempts left.
                let lab_config = lab_config_path().map(|p| p.as_path());
                let timeout = crate::config::question_timeout_in_worker(lab_config);
                let answer = find_pr_answer(repo, &pr_number, &minion_id, q, timeout).await;
                if answer.is_none() {
                    log::debug!("{minion_id} waits for an answer on PR #{pr_number}");
                    continue;
                }
                answer
            }
            None => None,
        };
        let answered = answer.is_some();

        let since = info.last_review_check_time.unwrap_or(info.started_at);
        let filter = FeedbackFilter::load(&host, &owner, &repo_name, &pr_number);
        let unaddressed =
            pr_monitor::count_unaddressed_reviews(&reviews, &minion_id, since, &filter);

        // Its monitor exited during a quota pause that has now ended, so
        // held feedback (comments, failed CI) may still need handling even
        // when no formal review or conflict shows up here.
        let quota_wait_over = quota_wait_over(&info, Utc::now());
        // The PR is known to be open here (Merged/Closed `continue`d above).
        if !should_wake_minion(true, unaddressed, has_merge_conflict)
            && !quota_wait_over
            && !answered
            && !ci_failed
        {
            log::debug!(
                "No wake needed for {} (unaddressed={}, conflict={})",
                minion_id,
                unaddressed,
                has_merge_conflict
            );
            continue;
        }

        // Build a wake_reason that captures all triggers. This string is stored as
        // registry metadata for observability (visible in `gru status` and the JSON).
        // It is NOT sent to the agent as a prompt — conflict resolution is handled by
        // monitor_pr_lifecycle's MergeConflict re-detection path, and review handling
        // is driven by last_review_check_time.
        let issue_display = info.issue.map_or("?".to_string(), |n| n.to_string());
        let wake_reason = match (unaddressed > 0, has_merge_conflict) {
            _ if matches!(answer, Some(PrAnswer::TimedOut(_))) => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): its question on PR #{} got no answer in time",
                    minion_id,
                    issue_display,
                    info.repo,
                    pr_number
                );
                format!("Go ahead without an answer to the question on PR #{pr_number}")
            }
            _ if answered => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): its question on PR #{} was answered",
                    minion_id,
                    issue_display,
                    info.repo,
                    pr_number
                );
                format!("Continue with the answer to the question on PR #{pr_number}")
            }
            _ if ci_failed => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): GitHub runs CI on PR #{} again, and it failed",
                    minion_id,
                    issue_display,
                    info.repo,
                    pr_number
                );
                format!("Fix CI on PR #{pr_number}")
            }
            (true, true) => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): {} new review(s) + merge conflict on PR #{}",
                    minion_id,
                    issue_display,
                    info.repo,
                    unaddressed,
                    pr_number
                );
                format!(
                    "Address review comments and resolve merge conflicts on PR #{}",
                    pr_number
                )
            }
            (true, false) => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): {} new external review(s) on PR #{}",
                    minion_id,
                    issue_display,
                    info.repo,
                    unaddressed,
                    pr_number
                );
                format!("Address the review comments on PR #{}", pr_number)
            }
            (false, true) => {
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): merge conflict detected on PR #{}",
                    minion_id,
                    issue_display,
                    info.repo,
                    pr_number
                );
                format!("Rebase PR #{} to resolve merge conflicts", pr_number)
            }
            (false, false) => {
                // Only the ended quota pause triggered this wake.
                tprintln!(
                    "🔔 Waking up {} (issue #{}, {}): agent quota reset; resuming PR #{}",
                    minion_id,
                    issue_display,
                    info.repo,
                    pr_number
                );
                format!(
                    "Resume monitoring PR #{} after the agent quota reset",
                    pr_number
                )
            }
        };
        // A woken minion is resumed in its checkout. If cleanup removed it,
        // flipping to MonitoringPr would strand the minion (the resume chain
        // skips it and it is no longer Completed, so it can't be woken
        // again). Leave it Completed and tell the operator instead.
        if !info.has_resumable_dir() {
            tprintln!(
                "⚠️  {} ({}) needs attention on PR #{}, but its checkout was removed; \
                 holding the PR for human review.",
                minion_id,
                info.repo,
                pr_number
            );
            hold_unwakeable_pr(
                &host,
                &owner,
                &repo_name,
                &pr_number,
                &minion_id,
                hold_snapshot.clone(),
                checked_at,
            )
            .await;
            continue;
        }
        // The time a Minion spends waiting isn't its fault, so it doesn't fail.
        // Only a person can give it more, though.
        if let Some(answer) = answer.filter(|_| info.deadline_passed()) {
            let repo = (&*host, &*owner, &*repo_name);
            report_expired_answer(repo, &pr_number, &minion_id, answer).await;
            continue;
        }
        let mid = minion_id.clone();
        if let Err(e) = with_registry(move |reg| {
            reg.update(&mid, |i| {
                i.set_phase(OrchestrationPhase::MonitoringPr);
                i.wake_reason = Some(wake_reason.clone());
            })
        })
        .await
        {
            log::warn!(
                "Failed to update registry for wake-up of {}: {}",
                minion_id,
                e
            );
            continue;
        }

        // Cleanup doesn't coordinate with this scan: it may have removed the
        // checkout between the check above and the flip. Re-check now that the
        // phase is MonitoringPr (resume selection will skip a checkout-less
        // entry) and restore Completed so a later scan can still see it.
        if !info.has_resumable_dir() {
            let mid = minion_id.clone();
            if let Err(e) =
                with_registry(move |reg| reg.revert_wake_if_monitoring(&mid).map(|_| ())).await
            {
                log::warn!("Failed to restore {} to Completed: {}", minion_id, e);
            }
            tprintln!(
                "⚠️  {} ({}): checkout removed while waking for PR #{}; left Completed \
                 and holding the PR for human review.",
                minion_id,
                info.repo,
                pr_number
            );
            hold_unwakeable_pr(
                &host,
                &owner,
                &repo_name,
                &pr_number,
                &minion_id,
                hold_snapshot.clone(),
                checked_at,
            )
            .await;
            continue;
        }

        // Remove from resumed_this_session so the resume chain picks up the re-flipped
        // minion.  In practice a Completed minion should never be in this set (the resume
        // chain only inserts active-phase minions), but removing defensively ensures the
        // guard doesn't block a woken minion if that invariant ever breaks.
        resumed_this_session.remove(&minion_id);
    }

    Ok(())
}

/// Scan the registry for minions that can be resumed.
///
/// A minion is resumable if:
/// - Its process is not running. Two cases are distinguished:
///
///   1. `mode == Stopped` — the minion was cleanly stopped; no PID is present.
///   2. Running-mode (`Autonomous`/`Interactive`) with a recorded PID that is now
///      dead — e.g. after SIGKILL before cleanup could run.
///
///   We require a PID to be present for case 2 to avoid a false positive during the
///   transient startup window: `check_and_claim_session` sets `mode = Autonomous` but
///   the outer lab hasn't written the PID yet. In that window `is_running()` returns
///   false (no PID ⟹ false), which would incorrectly flag the minion as dead.
///   Gating on `pid.is_some()` excludes that window.
/// - Its orchestration phase is active (RunningAgent, CreatingPr, or MonitoringPr)
/// - Its worktree still exists on disk
/// - Its repo is in the Lab config
async fn find_resumable_minions(config: &LabConfig) -> Result<Vec<ResumableMinion>> {
    let repos = configured_repos(config);
    with_registry(move |registry| {
        let resumable = registry
            .list()
            .into_iter()
            .filter(|(_id, info)| {
                // Require pid.is_some() for the non-Stopped path: is_running() returns false
                // when pid is None, which would incorrectly flag a minion as dead during the
                // transient startup window where check_and_claim_session has set mode =
                // Autonomous but the lab hasn't written the PID yet.
                let process_dead =
                    info.mode == MinionMode::Stopped || (info.pid.is_some() && !info.is_running());
                process_dead
                    && info.orchestration_phase.is_active()
                    && info.has_resumable_dir()
                    && repos.contains(&info.repo)
            })
            .map(|(minion_id, info)| ResumableMinion { minion_id, info })
            .collect();
        Ok(resumable)
    })
    .await
}

/// Mark a minion as Completed in the registry.
/// Used when a minion's issue is closed or its PR is merged/closed.
async fn mark_minion_completed(minion_id: &str) {
    let mid = minion_id.to_string();
    if let Err(e) = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.set_phase(OrchestrationPhase::Completed);
        })
    })
    .await
    {
        log::warn!("Failed to mark {} as completed: {:#}", minion_id, e);
    }
}

/// Decision returned by [`check_pr_merge_state`] indicating whether a minion
/// should be resumed, skipped (PR merged/closed), or retried next poll.
#[derive(Debug, PartialEq)]
enum PrResumeDecision {
    /// PR is still open (or no PR exists) — proceed with resume.
    Resume,
    /// PR is merged or closed — mark minion as completed and skip.
    SkipCompleted { pr_num: u64 },
    /// Transient error checking PR state — skip this cycle, retry next poll.
    RetryNextPoll { pr_num: u64, error: String },
}

/// Check whether a minion's associated PR has been merged or closed.
///
/// This is a pure decision function that takes the result of the GitHub API call
/// as a parameter, making it easy to test without mocking.
fn check_pr_merge_state(
    pr_field: Option<&str>,
    pr_open_result: impl FnOnce(u64) -> Result<bool>,
) -> PrResumeDecision {
    let pr_str = match pr_field {
        Some(s) => s,
        None => return PrResumeDecision::Resume,
    };
    let pr_num = match pr_str.parse::<u64>() {
        Ok(n) => n,
        Err(_) => {
            log::warn!("Unparseable PR value '{}', skipping PR check", pr_str,);
            return PrResumeDecision::Resume;
        }
    };
    match pr_open_result(pr_num) {
        Ok(true) => PrResumeDecision::Resume,
        Ok(false) => PrResumeDecision::SkipCompleted { pr_num },
        Err(e) => PrResumeDecision::RetryNextPoll {
            pr_num,
            error: e.to_string(),
        },
    }
}

/// Mark a minion as failed in the registry and post an escalation comment on the issue.
async fn mark_exhausted_minion(minion_id: &str, info: &MinionInfo, host: &str, reason: &str) {
    let mid = minion_id.to_string();
    // Update registry to Failed
    if let Err(e) = with_registry(move |reg| {
        reg.update(&mid, |i| {
            i.set_phase(OrchestrationPhase::Failed);
        })
    })
    .await
    {
        log::warn!(
            "Failed to mark minion {} as exhausted in registry: {}",
            minion_id,
            e
        );
    }

    // Post escalation comment and mark failed on GitHub
    let (owner, repo_name) = match info.repo.split_once('/') {
        Some(parts) => parts,
        None => return,
    };
    let comment = format!(
        "⚠️ **Minion {} failed: {}.**\n\n\
         Phase at failure: `{:?}`\n\n\
         This issue needs human attention.{}",
        minion_id,
        reason,
        info.orchestration_phase,
        crate::progress_comments::minion_signature(minion_id),
    );
    if let Some(issue_num) = info.issue {
        let _ = github::post_comment_via_cli(host, owner, repo_name, issue_num, &comment).await;
        let _ = github::mark_issue_failed_via_cli(host, owner, repo_name, issue_num).await;
    }
}

/// Sort candidates by minion ID descending (most recent first) and deduplicate by
/// `(repo, issue_number)`, keeping only the first (highest-ID) candidate per issue.
///
/// IDs are zero-padded base36 strings — `(length DESC, lowercased-string DESC)` gives the
/// correct numeric order and handles legacy uppercase IDs produced by older gru versions.
fn sort_and_dedup_resumable(mut candidates: Vec<ResumableMinion>) -> Vec<ResumableMinion> {
    candidates.sort_by_cached_key(|c| {
        let key = c.minion_id.to_ascii_lowercase();
        std::cmp::Reverse((c.minion_id.len(), key))
    });

    let mut seen: HashSet<(String, Option<u64>)> = HashSet::new();
    candidates
        .into_iter()
        .filter(|c| seen.insert((c.info.repo.clone(), c.info.issue)))
        .collect()
}

/// Determine whether a resume candidate should be skipped, and handle side-effects
/// (marking closed issues as completed, marking exhausted minions as failed).
///
/// Returns `true` if the candidate should be resumed, `false` to skip.
///
/// All errors (registry access, GitHub API) are handled internally by logging
/// and returning `false` — a single candidate failure should never abort the
/// entire resume loop.
async fn should_resume_candidate(
    candidate: &ResumableMinion,
    host: &str,
    max_attempts: u32,
) -> bool {
    let issue_display = candidate
        .info
        .issue
        .map_or("?".to_string(), |n| n.to_string());

    // Cross-cycle guard: skip if another minion for this issue is already running
    match is_issue_claimed(&candidate.info.repo, candidate.info.issue).await {
        Ok(true) => {
            log::info!(
                "Skipping {} (issue #{}, {}): another minion for this issue is already running",
                candidate.minion_id,
                issue_display,
                candidate.info.repo,
            );
            return false;
        }
        Ok(false) => {}
        Err(e) => {
            log::warn!(
                "⚠️  Failed to check if issue #{} is claimed: {} — skipping to be safe",
                issue_display,
                e,
            );
            return false;
        }
    }

    // A newer Minion for this issue (`--force-new`) replaced this one and waits
    // for an answer.
    if let Some(issue) = candidate.info.issue {
        if let Some(waiting) = waiting_owner(&candidate.info.repo, issue)
            .await
            .filter(|id| *id != candidate.minion_id)
        {
            log::info!(
                "Skipping {} (issue #{}, {}): Minion {} is waiting for an answer",
                candidate.minion_id,
                issue,
                candidate.info.repo,
                waiting,
            );
            return false;
        }
    }

    // Skip minions whose issue is already closed (PR merged or issue resolved)
    let (owner, repo_name) = match candidate.info.repo.split_once('/') {
        Some(parts) => parts,
        None => return false,
    };
    // When no issue number is set, skip the closed-issue check entirely
    let issue_closed_result = if let Some(issue_num) = candidate.info.issue {
        github::is_issue_closed_via_cli(owner, repo_name, host, issue_num).await
    } else {
        Ok(false)
    };
    match issue_closed_result {
        Ok(true) => {
            tprintln!(
                "⏭️  Skipping {} (issue #{}, {}): issue is closed",
                candidate.minion_id,
                issue_display,
                candidate.info.repo,
            );
            mark_minion_completed(&candidate.minion_id).await;
            return false;
        }
        Ok(false) => {
            // Issue is still open — but the PR may already be merged
            // (e.g. PR body lacked "Closes #N" so the issue wasn't auto-closed).
            let pr_field = candidate.info.pr.as_deref();
            let decision = check_pr_merge_state(pr_field, |pr_num| {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(github::is_pr_open_via_cli(owner, repo_name, host, pr_num))
                })
            });
            match decision {
                PrResumeDecision::Resume => {} // proceed with resume
                PrResumeDecision::SkipCompleted { pr_num } => {
                    tprintln!(
                        "⏭️  Skipping {} (issue #{}, {}): PR #{} is merged/closed",
                        candidate.minion_id,
                        issue_display,
                        candidate.info.repo,
                        pr_num,
                    );
                    mark_minion_completed(&candidate.minion_id).await;
                    return false;
                }
                PrResumeDecision::RetryNextPoll { pr_num, error } => {
                    log::warn!(
                        "⚠️  Failed to check PR #{} state for {} (issue #{}): {} — will retry next poll",
                        pr_num,
                        candidate.minion_id,
                        issue_display,
                        error,
                    );
                    return false;
                }
            }
        }
        Err(e) => {
            log::warn!(
                "⚠️  Failed to check issue state for {} (issue #{}): {} — will retry next poll",
                candidate.minion_id,
                issue_display,
                e,
            );
            return false;
        }
    }

    // An answered question: `gru resume` checks the deadline itself, and leaves
    // the Minion waiting instead of failing it.
    if candidate.info.orchestration_phase == OrchestrationPhase::Waiting {
        return true;
    }

    // Asked on its PR, and its monitor was interrupted: the wake scan deals with
    // the answer, and with the deadline.
    if candidate.info.pr_question.is_some() && candidate.info.deadline_passed() {
        mark_minion_completed(&candidate.minion_id).await;
        return false;
    }

    // Skip minions whose timeout_deadline has passed
    if let Some(deadline) = candidate.info.timeout_deadline {
        if Utc::now() >= deadline {
            tprintln!(
                "⏭️  Skipping {} (issue #{}, {}): timeout_deadline has passed",
                candidate.minion_id,
                issue_display,
                candidate.info.repo,
            );
            mark_exhausted_minion(
                &candidate.minion_id,
                &candidate.info,
                host,
                "timeout deadline has passed",
            )
            .await;
            return false;
        }
    }

    // Skip minions that have exceeded max attempts
    if candidate.info.attempt_count > max_attempts {
        tprintln!(
            "⏭️  Skipping {} (issue #{}, {}): attempt_count {} > max {}",
            candidate.minion_id,
            issue_display,
            candidate.info.repo,
            candidate.info.attempt_count,
            max_attempts,
        );
        let reason = format!("exceeded maximum resume attempts ({})", max_attempts);
        mark_exhausted_minion(&candidate.minion_id, &candidate.info, host, &reason).await;
        return false;
    }

    true
}

/// The issue to claim before resuming `candidate`: set only for a Minion
/// whose agent run stopped on quota (phase `RunningAgent`), since that exit
/// gave the issue back to the ready label. A Minion monitoring a PR can also
/// carry a pause (its monitor exited during one), but its issue was never
/// released, and the rollback after a failed spawn would wrongly free it.
fn quota_reclaim_target(candidate: &ResumableMinion) -> Option<(&str, &str, u64)> {
    candidate.info.quota_paused_until?;
    if candidate.info.orchestration_phase != OrchestrationPhase::RunningAgent {
        return None;
    }
    let issue = candidate.info.issue?;
    let (owner, repo) = candidate.info.repo.split_once('/')?;
    Some((owner, repo, issue))
}

/// Spawn a resume process for a candidate and write its PID to the registry.
///
/// Returns `true` if the resume was successful and the child was added to `children`.
async fn try_resume_candidate(
    candidate: &ResumableMinion,
    host: &str,
    children: &mut Vec<SpawnedChild>,
) -> bool {
    match spawn_resume(&candidate.minion_id).await {
        Ok(child) => {
            // Write the `gru resume` PID to registry immediately to prevent
            // duplicate spawns. The inner agent subprocess will later
            // overwrite this with the agent PID via pid_callback.
            if let Some(pid) = child.id() {
                let mid = candidate.minion_id.clone();
                if let Err(e) = with_registry(move |registry| {
                    registry.update(&mid, |info| {
                        info.pid = Some(pid);
                        info.pid_start_time = crate::minion_registry::get_process_start_time(pid);
                        info.mode = MinionMode::Autonomous;
                    })
                })
                .await
                {
                    log::warn!(
                        "⚠️  Failed to write PID for resumed {}: {}",
                        candidate.minion_id,
                        e
                    );
                }
            }
            children.push(SpawnedChild {
                child,
                resumed_minion: Some(ResumedMinion {
                    minion_id: candidate.minion_id.clone(),
                    host: host.to_string(),
                    spawned_at: Instant::now(),
                    answer: None,
                }),
                spawn_meta: None, // Resumed minions don't need label restoration
            });
            true
        }
        Err(e) => {
            log::warn!(
                "⚠️  Failed to resume {} for issue #{}: {}",
                candidate.minion_id,
                candidate
                    .info
                    .issue
                    .map_or("?".to_string(), |n| n.to_string()),
                e
            );
            false
        }
    }
}

/// Returns `true` if the session-level guard should block this minion from being
/// re-resumed. MonitoringPr minions are exempted because they are long-lived and
/// expected to be re-entered across poll cycles (e.g. review agent exits or crashes).
/// CreatingPr and RunningAgent are transient phases that should complete in a single
/// session; re-entering them suggests a persistent failure the guard should contain.
/// The `attempt_count > max_attempts` check in `should_resume_candidate` is the
/// ultimate circuit breaker — `attempt_count` is incremented by `resume.rs` on every
/// re-entry (refunded when the run stops on quota), so crash-looping MonitoringPr
/// minions still get terminated.
fn is_blocked_by_session_guard(
    minion_id: &str,
    phase: &OrchestrationPhase,
    resumed_this_session: &HashSet<String>,
) -> bool {
    resumed_this_session.contains(minion_id) && phase != &OrchestrationPhase::MonitoringPr
}

/// The quota-paused Minion that owns an issue, if any (see
/// [`find_quota_paused_owner`]).
async fn quota_paused_owner(repo_full: &str, issue: u64) -> Option<String> {
    let repo = repo_full.to_string();
    with_registry(move |registry| {
        Ok(find_quota_paused_owner(
            &registry.find_by_issue(&repo, issue),
        ))
    })
    .await
    .unwrap_or_else(|e| {
        log::warn!("⚠️  Failed to read registry for issue #{}: {:#}", issue, e);
        None
    })
}

/// The Minion waiting for an answer to a question on an issue, if any (see
/// [`find_waiting_owner`]).
async fn waiting_owner(repo_full: &str, issue: u64) -> Option<String> {
    let repo = repo_full.to_string();
    with_registry(move |registry| Ok(find_waiting_owner(&registry.find_by_issue(&repo, issue))))
        .await
        .unwrap_or_else(|e| {
            log::warn!("⚠️  Failed to read registry for issue #{}: {:#}", issue, e);
            None
        })
}

/// Labels an issue `gru:waiting` that the Lab found without that label although
/// `minion_id` waits for an answer on it (see [`waiting_owner`]).
async fn restore_waiting_label(host: &str, owner: &str, repo: &str, issue: u64, minion_id: &str) {
    log::info!(
        "⏸️  Leaving issue #{issue} in {owner}/{repo} alone: Minion {minion_id} asked a question \
         on it. Labeling it {}; the Minion continues once a maintainer replies or the question times out",
        labels::WAITING
    );
    if let Err(e) = github::mark_issue_waiting_via_cli(host, owner, repo, issue).await {
        log::warn!("⚠️  Failed to label issue #{issue} in {owner}/{repo}: {e:#}");
    }
}

/// Picks the issue's latest Minion if it asked a question and can still be
/// resumed. An older one doesn't count: `--force-new` replaced it. One-shot
/// Minions (`prompt`, `review`) don't replace it.
fn find_waiting_owner(minions: &[(String, MinionInfo)]) -> Option<String> {
    minions
        .iter()
        .filter(|(_, info)| crate::minion_registry::is_pr_monitoring_command(&info.command))
        .max_by_key(|(_, info)| info.last_activity)
        .filter(|(_, info)| {
            info.orchestration_phase == OrchestrationPhase::Waiting && info.has_resumable_dir()
        })
        .map(|(id, _)| id.clone())
}

/// Picks a non-terminal Minion with a recorded quota pause and an existing
/// worktree: it will resume the issue itself, so Lab must not claim it.
fn find_quota_paused_owner(minions: &[(String, MinionInfo)]) -> Option<String> {
    minions
        .iter()
        .find(|(_, info)| {
            info.quota_paused_until.is_some()
                && info.orchestration_phase == OrchestrationPhase::RunningAgent
                && info.has_resumable_dir()
        })
        .map(|(id, _)| id.clone())
}

/// Whether a resume candidate must wait because of an agent quota pause.
///
/// Holds Minions with a pending Lab retry (a quota wait owns the issue and
/// resumes it through `gru do`), Minions whose last direct resume stopped on
/// quota less than its minimum wait ago (see [`handle_resumed_quota_exit`]),
/// and Minions in the agent phase, or about to go back to it with the answer to
/// a question, whose agent is paused. Minions
/// monitoring a PR resume anyway: their review responses wait for the quota,
/// but CI fixes and auto-rebase can run on the fallback agent meanwhile (the
/// PR monitor holds review and comment feedback during the pause so conflicts
/// and failed CI are still seen).
fn held_for_quota(
    config: &LabConfig,
    candidate: &ResumableMinion,
    retry_queue: &RetryQueue,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> bool {
    if let (Some(issue), Some(host), Some((owner, repo))) = (
        candidate.info.issue,
        host_for_repo(config, &candidate.info.repo),
        candidate.info.repo.split_once('/'),
    ) {
        if retry_queue.has_pending(&host, owner, repo, issue) {
            log::debug!(
                "Skipping resume of {}: a Lab retry is pending for issue #{}",
                candidate.minion_id,
                issue
            );
            return true;
        }
    }
    if let Some(until) = retry_queue.resume_quota_hold(&candidate.minion_id, Utc::now()) {
        log::debug!(
            "Skipping resume of {}: its last resume stopped on quota (until {})",
            candidate.minion_id,
            crate::agent_quota::format_until(until)
        );
        return true;
    }
    if !matches!(
        candidate.info.orchestration_phase,
        OrchestrationPhase::RunningAgent | OrchestrationPhase::Waiting
    ) {
        return false;
    }
    let target = candidate.info.current_quota_target(Some(config));
    match pause_end(&target) {
        Some(until) => {
            log::info!(
                "⏸️  Not resuming {}: agent {} quota exhausted until {}",
                candidate.minion_id,
                target,
                crate::agent_quota::format_until(until)
            );
            true
        }
        None => false,
    }
}

/// Resume interrupted minions, filling available slots before new issue claims.
///
/// Returns the number of minions successfully resumed.
async fn resume_interrupted_minions(
    config: &LabConfig,
    children: &mut Vec<SpawnedChild>,
    available: &mut usize,
    max_attempts: u32,
    resumed_this_session: &mut HashSet<String>,
    retry_queue: &RetryQueue,
) -> Result<usize> {
    if *available == 0 {
        return Ok(0);
    }

    let resumable: Vec<_> = find_resumable_minions(config)
        .await?
        .into_iter()
        .filter(|c| {
            let blocked = is_blocked_by_session_guard(
                &c.minion_id,
                &c.info.orchestration_phase,
                resumed_this_session,
            );
            if blocked {
                log::debug!(
                    "Skipping {} (issue #{}, {}): already resumed this session",
                    c.minion_id,
                    c.info.issue.map_or("?".to_string(), |n| n.to_string()),
                    c.info.repo,
                );
            }
            !blocked
        })
        .filter(|c| !held_for_quota(config, c, retry_queue, pause_end))
        // A retry dispatched this cycle owns the issue until its `gru do`
        // registers itself; don't resume the old Minion alongside it.
        .filter(|c| {
            !children.iter().any(|child| {
                child.spawn_meta.as_ref().is_some_and(|meta| {
                    c.info.issue == Some(meta.issue_number)
                        && c.info.repo == github::repo_slug(&meta.owner, &meta.repo)
                })
            })
        })
        .collect();
    if resumable.is_empty() {
        return Ok(0);
    }

    // Sort by recency and deduplicate per (repo, issue): only the most recent minion
    // per issue is retained, preventing concurrent resumes for the same issue.
    let resumable = sort_and_dedup_resumable(resumable);

    tprintln!(
        "🔄 Found {} resumable Minion(s) from previous session",
        resumable.len()
    );

    let mut resumed = 0;

    for candidate in &resumable {
        if *available == 0 || shutting_down() || low_disk(config) {
            break;
        }

        let host = match host_for_repo(config, &candidate.info.repo) {
            Some(h) => h,
            None => continue,
        };

        if !should_resume_candidate(candidate, &host, max_attempts).await {
            continue;
        }

        // should_resume_candidate may have made GitHub calls whose retries
        // were cancelled; don't launch a resume once shutdown has begun.
        if shutting_down() || low_disk(config) {
            break;
        }

        tprintln!(
            "♻️  Resuming {} (issue #{}, {}, phase: {:?})",
            candidate.minion_id,
            candidate
                .info
                .issue
                .map_or("?".to_string(), |n| n.to_string()),
            candidate.info.repo,
            candidate.info.orchestration_phase,
        );

        // A quota exit restored the ready label for the requeue. If this
        // Lab restarted since, that retry is gone and the issue still looks
        // available: claim it again before the resume works on it.
        let reclaim = quota_reclaim_target(candidate);
        if let Some((owner, repo, issue)) = reclaim {
            // A human may have stopped the work during the wait. The retry
            // dispatcher drops those retries; the resume must too, or it
            // would claim the issue right back.
            match github::has_any_label_via_cli(&host, owner, repo, issue, labels::NO_RETRY).await {
                Ok(Some(label)) => {
                    log::info!(
                        "⏭️  Issue #{} has {} — not resuming quota-paused {}",
                        issue,
                        label,
                        candidate.minion_id
                    );
                    fail_quota_paused_minions(&candidate.info.repo, issue).await;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!(
                        "⚠️  Failed to check labels on issue #{} before resuming {}: {} — will retry",
                        issue,
                        candidate.minion_id,
                        e
                    );
                    continue;
                }
            }
            if let Err(e) =
                github::claim_issue_via_cli(&host, owner, repo, issue, &config.daemon.label).await
            {
                log::warn!(
                    "⚠️  Failed to reclaim issue #{} before resuming {}: {} — will retry",
                    issue,
                    candidate.minion_id,
                    e
                );
                continue;
            }
            if low_disk(config) {
                release_claim(&host, owner, repo, issue, &config.daemon.label).await;
                break;
            }
        }

        // Record this minion as attempted regardless of outcome
        resumed_this_session.insert(candidate.minion_id.clone());

        if try_resume_candidate(candidate, &host, children).await {
            resumed += 1;
            *available -= 1;
        } else if let Some((owner, repo, issue)) = reclaim {
            release_claim(&host, owner, repo, issue, &config.daemon.label).await;
        }
    }

    if resumed > 0 {
        tprintln!("✅ Resumed {} Minion(s)", resumed);
    }

    Ok(resumed)
}

/// Puts the ready label back on an issue whose claim led to no start.
async fn release_claim(host: &str, owner: &str, repo: &str, issue: u64, label: &str) {
    if let Err(e) =
        github::edit_labels_via_cli(host, owner, repo, issue, &[label], &[labels::IN_PROGRESS])
            .await
    {
        log::warn!("⚠️  Failed to restore labels on issue #{}: {}", issue, e);
    }
}

/// Finds the stopped Minions that wait for an answer to a question.
async fn find_waiting_minions(config: &LabConfig) -> Result<Vec<ResumableMinion>> {
    let repos = configured_repos(config);
    with_registry(move |registry| {
        Ok(registry
            .list()
            .into_iter()
            .filter(|(id, info)| {
                info.orchestration_phase == OrchestrationPhase::Waiting
                    && (info.mode == MinionMode::Stopped || !info.is_running())
                    && repos.contains(&info.repo)
                    && info.issue.is_some_and(|issue| {
                        find_waiting_owner(&registry.find_by_issue(&info.repo, issue)).as_ref()
                            == Some(id)
                    })
            })
            .map(|(minion_id, info)| ResumableMinion { minion_id, info })
            .collect())
    })
    .await
}

/// How long after a Minion's last activity its question may be missing from the
/// issue's comments before Gru says so.
const MISSING_QUESTION_GRACE: chrono::Duration = chrono::Duration::minutes(5);

/// Resumes waiting Minions whose question a maintainer has answered, or nobody
/// within `[agent] question_timeout`. `gru resume` reads the replies again, so a
/// late one still counts, and passes them to the agent. If the question is gone, says so on the issue, once.
///
/// Returns the number of Minions resumed.
async fn resume_answered_minions(
    config: &LabConfig,
    children: &mut Vec<SpawnedChild>,
    available: &mut usize,
    max_attempts: u32,
    resumed_this_session: &mut HashSet<String>,
    retry_queue: &mut RetryQueue,
) -> Result<usize> {
    let mut resumed = 0;
    if *available == 0 {
        return Ok(resumed);
    }
    for candidate in find_waiting_minions(config).await? {
        if *available == 0 || shutting_down() || low_disk(config) {
            break;
        }
        let (minion_id, info) = (&candidate.minion_id, &candidate.info);
        let (Some(issue), Some((owner, repo)), Some(host)) = (
            info.issue,
            info.repo.split_once('/'),
            host_for_repo(config, &info.repo),
        ) else {
            continue;
        };
        if held_for_quota(config, &candidate, retry_queue, pause_end)
            || retry_queue.is_report_held(minion_id, Utc::now())
        {
            continue;
        }
        let thread =
            crate::commands::fix::Replies::fetch(&host, owner, repo, issue, minion_id, info).await;
        let (reply, why) = match thread {
            Ok(QuestionThread::Found(replies)) => {
                let (failed, now) = (info.failed_answer, Utc::now());
                let timeout = config.agent.question_timeout.0;
                if let Some(answer) = replies.latest_answer(failed) {
                    (answer, "its question was answered".to_string())
                } else if let Some(question) = replies.timed_out(failed, timeout, now) {
                    let waited = replies.waited(now).unwrap_or_default();
                    let waited = crate::commands::fix::format_wait(waited);
                    (
                        question,
                        format!("no answer to its question after {waited}"),
                    )
                } else {
                    continue;
                }
            }
            Ok(QuestionThread::Missing { reported }) => {
                // A question posted just now may not be listed yet.
                let settled = Utc::now() - info.last_activity > MISSING_QUESTION_GRACE;
                if !reported
                    && settled
                    && should_resume_candidate(&candidate, &host, max_attempts).await
                    && !shutting_down()
                {
                    log::warn!(
                        "⚠️  The question of Minion {minion_id} is gone from issue #{issue}"
                    );
                    let reported = crate::commands::fix::report_missing_question(
                        (&host, owner, repo),
                        issue,
                        minion_id,
                        info.last_question_number,
                    )
                    .await;
                    note_report(minion_id, issue, reported, retry_queue);
                }
                continue;
            }
            Err(e) => {
                log::warn!("⚠️  Failed to look for an answer for Minion {minion_id}: {e:#}");
                continue;
            }
        };
        if !should_resume_candidate(&candidate, &host, max_attempts).await
            || shutting_down()
            || low_disk(config)
        {
            continue;
        }

        tprintln!(
            "💬 Resuming {minion_id} (issue #{issue}, {}): {why}",
            info.repo
        );
        let log_start = resume_log_path(minion_id)
            .and_then(|path| Ok(std::fs::metadata(path)?.len()))
            .unwrap_or(0);
        let answer = AnswerResume { reply, log_start };
        if try_resume_candidate(&candidate, &host, children).await {
            if let Some(child) = children.last_mut().and_then(|c| c.resumed_minion.as_mut()) {
                child.answer = Some(answer);
            }
            // This starts a new run, which may be resumed if interrupted.
            resumed_this_session.remove(minion_id);
            resumed += 1;
            *available -= 1;
        } else if !matches!(is_issue_claimed(&info.repo, Some(issue)).await, Ok(true)) {
            // Not because someone else just started it.
            let fallback = "it couldn't be started";
            report_unstarted_answer_resume(minion_id, &host, &answer, fallback, retry_queue).await;
        }
    }
    Ok(resumed)
}

/// Fetch candidate issues for a single repository, with fallback on failure.
async fn fetch_candidate_issues(
    owner: &str,
    repo: &str,
    host: &str,
    label: &str,
    repo_spec: &str,
) -> Option<Vec<github::CandidateIssue>> {
    match list_ready_issues_via_cli(owner, repo, host, label).await {
        Ok(issues) => Some(issues),
        Err(cli_err) => {
            log::warn!(
                "⚠️  CLI issue fetch failed for {}: {}, trying basic CLI fallback",
                repo_spec,
                cli_err
            );
            match fallback_list_issues(owner, repo, host, label).await {
                Ok(issues) => Some(issues),
                Err(e) => {
                    log::warn!("⚠️  Fallback also failed for {}: {:#}", repo_spec, e);
                    None
                }
            }
        }
    }
}

/// Parsed repository identity for a single poll cycle iteration.
struct RepoContext<'a> {
    host: String,
    owner: String,
    repo: String,
    /// Canonical `owner/repo` slug.
    full: String,
    /// Original repo spec string from config (for log messages).
    spec: &'a str,
}

/// Try to claim and spawn a Minion for a single issue.
///
/// Assumes the caller has already checked for dependency blockers and that the
/// issue is not already claimed. Returns `Ok(true)` if a minion was successfully
/// spawned, `Ok(false)` if the claim or spawn failed.
async fn try_spawn_for_issue(
    config: &LabConfig,
    ctx: &RepoContext<'_>,
    issue_number: u64,
    label: &str,
    agent_name: &str,
    quota_target: QuotaTarget,
    children: &mut Vec<SpawnedChild>,
) -> Result<bool> {
    // Remove any dead registry entries before claiming, so that stale entries
    // with recycled PIDs cannot cause `check_existing_minions` to block the spawn.
    prune_dead_entries_for_issue(&ctx.full, issue_number).await;

    // Try to claim the issue via CLI
    if let Err(e) =
        github::claim_issue_via_cli(&ctx.host, &ctx.owner, &ctx.repo, issue_number, label).await
    {
        log::warn!(
            "⚠️  Failed to claim issue {}/issues/{}: {}",
            ctx.spec,
            issue_number,
            e
        );
        return Ok(false);
    }

    // Successfully claimed, spawn Minion
    match spawn_minion(config, &ctx.full, &ctx.host, issue_number, agent_name).await {
        Ok(child) => {
            // Write PID to registry immediately (if the subprocess has
            // already created the entry) to prevent duplicate spawns.
            if let Some(pid) = child.id() {
                let repo_cl = ctx.full.clone();
                if let Err(e) = with_registry(move |registry| {
                    let entries = registry.find_by_issue(&repo_cl, issue_number);
                    if entries.is_empty() {
                        log::debug!(
                            "No registry entry yet for issue #{} — \
                             subprocess will register its own PID",
                            issue_number
                        );
                    }
                    for (mid, entry_info) in entries {
                        // Skip terminal entries (Failed/Completed): they must
                        // not be stamped with the new child's PID or their phase
                        // would appear live to check_existing_minions, causing
                        // EXIT_ALREADY_RUNNING and a thrash loop (issue #879).
                        if entry_info.orchestration_phase.is_terminal() {
                            continue;
                        }
                        // Never overwrite a genuinely live owner's PID (e.g. a
                        // running agent that started after Lab's liveness
                        // check): that would hide it from session exclusion.
                        if entry_info.is_validated_running() {
                            continue;
                        }
                        // Likewise a live owner that hasn't recorded a PID yet
                        // (launcher, prompt, review): stamping this child's PID
                        // would make `gru stop` signal the wrong process.
                        if crate::minion_lock::lock_state(&mid)
                            == crate::minion_lock::LockState::Owner
                        {
                            continue;
                        }
                        registry.update(&mid, |info| {
                            info.pid = Some(pid);
                            info.pid_start_time =
                                crate::minion_registry::get_process_start_time(pid);
                            info.mode = MinionMode::Autonomous;
                        })?;
                    }
                    Ok(())
                })
                .await
                {
                    log::warn!(
                        "⚠️  Failed to write PID for new spawn on issue #{}: {}",
                        issue_number,
                        e
                    );
                }
            }
            children.push(SpawnedChild {
                child,
                resumed_minion: None,
                spawn_meta: Some(SpawnMeta {
                    host: ctx.host.clone(),
                    owner: ctx.owner.clone(),
                    repo: ctx.repo.clone(),

                    issue_number,
                    ready_label: label.to_string(),
                    spawned_at: Instant::now(),
                    retry_attempt: 0, // first attempt, not a retry
                    quota_target,
                    quota_waits: 0,
                }),
            });
            tprintln!("✨ Spawned Minion for {}/issues/{}", ctx.spec, issue_number);
            Ok(true)
        }
        Err(e) => {
            log::warn!(
                "⚠️  Failed to spawn Minion for {}/issues/{}: {}",
                ctx.spec,
                issue_number,
                e
            );
            // Unclaim the issue since we failed to spawn: remove in-progress, restore ready label
            if let Err(e) = github::edit_labels_via_cli(
                &ctx.host,
                &ctx.owner,
                &ctx.repo,
                issue_number,
                &[label],
                &[labels::IN_PROGRESS],
            )
            .await
            {
                log::warn!(
                    "⚠️  Failed to restore labels on issue #{}: {} \
                     — issue may need manual label fix",
                    issue_number,
                    e
                );
            }
            Ok(false)
        }
    }
}

/// True if the issue already has a pending retry or a tracked spawned child,
/// so ordinary polling must not claim it again (which would reset retry
/// counts or start a duplicate worker).
fn candidate_already_tracked(
    retry_queue: &RetryQueue,
    children: &[SpawnedChild],
    host: &str,
    owner: &str,
    repo: &str,
    issue_number: u64,
) -> bool {
    retry_queue.has_pending(host, owner, repo, issue_number)
        || children.iter().any(|child| {
            child.spawn_meta.as_ref().is_some_and(|meta| {
                meta.host == host
                    && meta.owner == owner
                    && meta.repo == repo
                    && meta.issue_number == issue_number
            })
        })
}

/// Poll all configured repositories for ready issues and spawn Minions for them.
///
/// Returns the number of minions successfully spawned.
async fn spawn_for_candidate_issues(
    config: &LabConfig,
    children: &mut Vec<SpawnedChild>,
    available: &mut usize,
    label: &str,
    shutdown_flag: &AtomicBool,
    retry_queue: &mut RetryQueue,
) -> Result<usize> {
    let mut spawned = 0usize;

    for repo_spec in &config.daemon.repos {
        if *available == 0 || shutdown_flag.load(Ordering::Acquire) || low_disk(config) {
            break;
        }

        let (host, owner, repo) = match parse_repo_entry_with_hosts(repo_spec, &config.github_hosts)
        {
            Some(parsed) => parsed,
            None => {
                log::warn!("⚠️  Invalid repo format: '{}', skipping", repo_spec);
                continue;
            }
        };
        let ctx = RepoContext {
            full: github::repo_slug(&owner, &repo),
            host,
            owner,
            repo,
            spec: repo_spec,
        };

        let primary = config.default_agent_for_repo(&ctx.host, &ctx.owner, &ctx.repo);
        let agent_name = match choose_lab_agent(config, primary, pause_end) {
            LabAgentChoice::Use(agent) => {
                if agent != primary {
                    log::info!(
                        "⏸️  Agent '{}' is paused (quota); claiming {} issues with fallback '{}'",
                        primary,
                        ctx.spec,
                        agent
                    );
                }
                agent
            }
            LabAgentChoice::Paused { target, until } => {
                log::info!(
                    "⏸️  Not claiming issues in {}: agent {} quota exhausted until {}",
                    ctx.spec,
                    target,
                    crate::agent_quota::format_until(until)
                );
                continue;
            }
        };

        let mut candidates =
            match fetch_candidate_issues(&ctx.owner, &ctx.repo, &ctx.host, label, ctx.spec).await {
                Some(c) => c,
                None => continue,
            };

        // Sort candidates by priority label (stable sort preserves GitHub's default order within tiers)
        candidates.sort_by_key(|c| github::priority_sort_key(&c.labels));

        let candidate_count = candidates.len();
        let mut blocked_count = 0usize;
        let mut spawned_this_repo = 0usize;

        for candidate in &candidates {
            if *available == 0 || shutdown_flag.load(Ordering::Acquire) || low_disk(config) {
                break;
            }

            // The ready label is restored during backoff. An already-spawned
            // retry may also still be setting up its registry entry.
            if candidate_already_tracked(
                retry_queue,
                children,
                &ctx.host,
                &ctx.owner,
                &ctx.repo,
                candidate.number,
            ) {
                continue;
            }

            // Prune dead entries first so a recycled PID doesn't cause
            // `is_issue_claimed` to skip this issue before the spawn-time prune runs.
            prune_dead_entries_for_issue(&ctx.full, candidate.number).await;

            // A Minion paused on quota owns its issue even though the ready
            // label was restored for the requeue. After a Lab restart (the
            // in-memory quota wait is gone) resume_interrupted_minions picks
            // it up once its backend is free; claiming here would start a
            // second worker on the same issue.
            if let Some(owner) = quota_paused_owner(&ctx.full, candidate.number).await {
                log::debug!(
                    "Skipping issue #{}: owned by quota-paused Minion {}",
                    candidate.number,
                    owner
                );
                continue;
            }

            // Check if issue is already being worked on (by a live process)
            if is_issue_claimed(&ctx.full, Some(candidate.number)).await? {
                continue;
            }

            // `gru do` would continue a Minion that waits for an answer.
            if let Some(minion_id) = waiting_owner(&ctx.full, candidate.number).await {
                restore_waiting_label(
                    &ctx.host,
                    &ctx.owner,
                    &ctx.repo,
                    candidate.number,
                    &minion_id,
                )
                .await;
                continue;
            }

            // `gru do` auto-resumes an existing Minion on its own agent,
            // whichever agent Lab passes, so don't claim the issue (even with
            // the fallback) while that Minion's agent is paused.
            if let Some(target) = resumable_minion_agent(config, &ctx.full, candidate.number).await
            {
                if let Some(until) = pause_end(&target) {
                    log::debug!(
                        "Skipping issue #{}: its resumable Minion's agent {} is paused until {}",
                        candidate.number,
                        target,
                        crate::agent_quota::format_until(until)
                    );
                    continue;
                }
            }

            // Check if issue has unresolved dependencies (body parsing + API verify)
            let body = candidate.body.as_deref().unwrap_or("");
            let blockers = crate::dependencies::get_blockers(
                &ctx.host,
                &ctx.owner,
                &ctx.repo,
                candidate.number,
                body,
            )
            .await;
            if !blockers.is_empty() {
                let blocker_list: Vec<String> = blockers.iter().map(|n| format!("#{n}")).collect();
                log::info!(
                    "⏭️  Skipping issue #{}: blocked by {}",
                    candidate.number,
                    blocker_list.join(", ")
                );
                blocked_count += 1;
                continue;
            }

            // get_blockers may have run during a cancelled retry; don't start
            // the eligibility call once shutdown has begun.
            if shutdown_flag.load(Ordering::Acquire) {
                break;
            }

            // Revalidate issue state to prevent TOCTOU races between poll and dispatch
            if !github::is_issue_still_eligible(&ctx.owner, &ctx.repo, &ctx.host, candidate.number)
                .await
            {
                // The issue has been defused outside lab's view (closed, label changed,
                // or human intervention). Clear any pending retry counter so a future
                // re-claim starts from attempt zero.
                retry_queue.cancel(&ctx.host, &ctx.owner, &ctx.repo, candidate.number);
                continue;
            }

            // Re-check shutdown: the blocker and eligibility calls above fail
            // open, and a Ctrl-C that cancels their retries must not lead to a
            // claim and spawn during teardown.
            if shutdown_flag.load(Ordering::Acquire) || low_disk(config) {
                break;
            }

            if try_spawn_for_issue(
                config,
                &ctx,
                candidate.number,
                label,
                agent_name,
                quota_target(agent_name, Some(config)),
                children,
            )
            .await?
            {
                spawned += 1;
                spawned_this_repo += 1;
                *available -= 1;
            }
        }

        if candidate_count > 0 && spawned_this_repo == 0 && blocked_count > 0 {
            log::warn!(
                "🚫 {}/{} candidate issue(s) in {} blocked by dependencies — nothing spawned this cycle",
                blocked_count,
                candidate_count,
                ctx.spec
            );
        }
    }

    Ok(spawned)
}

/// Result of a poll cycle.
struct PollResult {
    /// Number of Minions spawned or resumed.
    spawned: usize,
    /// True when issue polling was skipped because no slots were available, or
    /// too little disk space. Work may be waiting, so the poll wasn't idle.
    held_back: bool,
}

/// Poll GitHub for ready issues and spawn Minions if slots are available.
///
/// Dispatch order: due retries (continuation first) → resumed minions → minions whose
/// question was answered or timed out → new issues.
///
/// Checks between major phases for cooperative cancellation.
/// When the flag is set (signal received), returns early at the next safe checkpoint
/// instead of continuing to the next API call.
#[allow(clippy::too_many_arguments)]
async fn poll_and_spawn(
    config: &LabConfig,
    children: &mut Vec<SpawnedChild>,
    retry_queue: &mut RetryQueue,
    no_resume: bool,
    resumed_this_session: &mut HashSet<String>,
    wake_check_times: &mut WakeCheckTimes,
    refusal_check_times: &mut WakeCheckTimes,
    shutdown_flag: &AtomicBool,
) -> Result<PollResult> {
    // Prune stale registry entries (worktrees that no longer exist, checking PR status)
    prune_stale_entries().await?;

    // Auto-archive stopped Minions with no signal after TTL
    if let Err(e) =
        crate::minion_registry::auto_archive_stopped_minions(config.daemon.archive_ttl_hours).await
    {
        log::warn!("Failed to auto-archive stopped Minions: {:#}", e);
    }

    if shutdown_flag.load(Ordering::Acquire) {
        return Ok(PollResult {
            spawned: 0,
            held_back: false,
        });
    }

    // Retries stay queued and nothing is claimed, so no attempts are used up.
    if low_disk(config) {
        return Ok(PollResult {
            spawned: 0,
            held_back: true,
        });
    }

    let max_attempts = config.daemon.max_resume_attempts;

    // First, as it may find a reason to wake a Minion.
    if let Err(e) = reconcile_refused_ci(config, refusal_check_times, shutdown_flag).await {
        log::warn!("⚠️  Failed to look for refused CI jobs: {e:#}");
    }

    // Wake up Completed minions with new external reviews or merge conflicts so they re-enter MonitoringPr.
    // Runs after prune_stale_entries so stale entries don't generate spurious wake-ups.
    if !no_resume {
        if let Err(e) = find_minions_needing_wake(
            config,
            max_attempts,
            wake_check_times,
            resumed_this_session,
            shutdown_flag,
        )
        .await
        {
            log::warn!("⚠️  Review wake scan error: {:#}", e);
        }
    }

    if shutdown_flag.load(Ordering::Acquire) {
        return Ok(PollResult {
            spawned: 0,
            held_back: false,
        });
    }

    // Calculate available slots using PID liveness (not registry status string)
    let mut available = available_slots(config.daemon.max_slots).await?;

    if available == 0 {
        // All slots occupied, skip issue polling
        return Ok(PollResult {
            spawned: 0,
            held_back: true,
        });
    }

    // Dispatch due retries first (continuation retries get priority over failure retries)
    let mut spawned = dispatch_due_retries(config, retry_queue, children, &mut available).await?;

    if available == 0 {
        if spawned > 0 {
            tprintln!();
        }
        return Ok(PollResult {
            spawned,
            held_back: false,
        });
    }

    if shutdown_flag.load(Ordering::Acquire) {
        return Ok(PollResult {
            spawned,
            held_back: false,
        });
    }

    // Resume interrupted minions, before claiming new issues
    let resumed = if no_resume {
        0
    } else {
        resume_interrupted_minions(
            config,
            children,
            &mut available,
            max_attempts,
            resumed_this_session,
            retry_queue,
        )
        .await?
    };
    spawned += resumed;

    if !no_resume && !shutdown_flag.load(Ordering::Acquire) {
        // Not worth giving up on new issues for.
        match resume_answered_minions(
            config,
            children,
            &mut available,
            max_attempts,
            resumed_this_session,
            retry_queue,
        )
        .await
        {
            Ok(resumed) => spawned += resumed,
            Err(e) => log::warn!("⚠️  Failed to check for answered questions: {e:#}"),
        }
    }

    if shutdown_flag.load(Ordering::Acquire) {
        return Ok(PollResult {
            spawned,
            held_back: false,
        });
    }

    if available == 0 {
        if spawned > 0 {
            tprintln!();
        }
        return Ok(PollResult {
            spawned,
            held_back: false,
        });
    }

    // Poll each configured repository and spawn minions for ready issues
    spawned += spawn_for_candidate_issues(
        config,
        children,
        &mut available,
        &config.daemon.label,
        shutdown_flag,
        retry_queue,
    )
    .await?;

    if spawned > 0 {
        tprintln!();
    }

    Ok(PollResult {
        spawned,
        held_back: false,
    })
}

/// Dispatch retry entries whose backoff has elapsed.
///
/// For each due retry:
/// 1. Validate the issue is still eligible (open, not already claimed)
/// 2. Spawn a new Minion process (failure retries get fresh sessions)
///
/// Note: Currently only failure retries are dispatched. Continuation retries
/// (which would reuse session-id/worktree via `spawn_resume`) are infrastructure
/// for #618 and are not yet enqueued or dispatched. When #618 lands, this function
/// should branch on `entry.kind` and call `spawn_resume` for continuations.
/// Returns the number of retries dispatched.
/// The agent of the Minion that `gru do` would auto-resume for this issue
/// (the most recently active non-terminal one with a worktree, as in
/// `check_existing_minions`), or `None` if it would start fresh.
async fn resumable_minion_agent(
    config: &LabConfig,
    repo_full: &str,
    issue: u64,
) -> Option<QuotaTarget> {
    let repo = repo_full.to_string();
    with_registry(move |registry| Ok(resume_target(registry.find_by_issue(&repo, issue))))
        .await
        .unwrap_or_else(|e| {
            log::warn!("⚠️  Failed to read registry for retry dispatch: {:#}", e);
            None
        })
        .map(|info| info.current_quota_target(Some(config)))
}

fn resume_target(mut minions: Vec<(String, MinionInfo)>) -> Option<MinionInfo> {
    minions.sort_by_key(|(_, info)| std::cmp::Reverse(info.last_activity));
    minions
        .into_iter()
        .find(|(_, info)| !info.orchestration_phase.is_terminal() && info.has_resumable_dir())
        .map(|(_, info)| info)
}

/// When a due retry must keep waiting for an agent quota, if at all.
///
/// An auto-resume (`resume_agent`) runs on its fixed agent, so it waits for
/// that agent's pause and the one that hit the quota (`quota_agent`), whichever
/// ends later. A fresh start runs on `choice` (possibly the quota fallback),
/// so it waits when `choice` found no usable agent, and for the pause of the
/// agent that hit the quota.
fn retry_hold_until(
    resume_agent: Option<&QuotaTarget>,
    quota_agent: Option<&QuotaTarget>,
    choice: &LabAgentChoice<'_>,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let choice_pause = match choice {
        LabAgentChoice::Paused { until, .. } => Some(*until),
        LabAgentChoice::Use(_) => None,
    };
    match resume_agent {
        // Auto-resume: the Minion keeps its own backend, so the repo's
        // agent choice doesn't matter.
        Some(agent) => pause_end(agent).max(quota_agent.and_then(&pause_end)),
        // Fresh start (e.g. a quota wait whose worktree is gone): it runs
        // on `choice`, so honor that pause as well as the quota backend's.
        None => choice_pause.max(quota_agent.and_then(&pause_end)),
    }
}

async fn dispatch_due_retries(
    config: &LabConfig,
    retry_queue: &mut RetryQueue,
    children: &mut Vec<SpawnedChild>,
    available: &mut usize,
) -> Result<usize> {
    let due = retry_queue.take_due();
    if due.is_empty() {
        return Ok(0);
    }

    let mut dispatched = 0usize;

    for entry in due {
        if *available == 0 || shutting_down() || low_disk(config) {
            // No slots or disk space left (or shutting down) — re-insert with original due_at preserved
            // so the backoff timer isn't reset on every slot-full poll cycle.
            retry_queue.reinsert(entry);
            continue;
        }

        let full_repo = format!("{}/{}", entry.owner, entry.repo);

        // Hold the retry while the agent it needs is paused on quota. If
        // `gru do` will auto-resume an existing Minion, that Minion keeps its
        // own agent whatever Lab passes, so wait on its backend (and on the
        // one that hit the quota). A fresh start waits only if neither the
        // repo's agent nor the quota fallback is usable.
        let resume_agent = resumable_minion_agent(config, &full_repo, entry.issue_number).await;
        let primary = config.default_agent_for_repo(&entry.host, &entry.owner, &entry.repo);
        let choice = choose_lab_agent(config, primary, pause_end);
        let held_until = retry_hold_until(
            resume_agent.as_ref(),
            entry.quota_agent.as_ref(),
            &choice,
            pause_end,
        );
        if let Some(until) = held_until {
            log::info!(
                "⏸️  Holding retry for {}/{}#{} until {} (agent quota)",
                entry.owner,
                entry.repo,
                entry.issue_number,
                crate::agent_quota::format_until(until)
            );
            let mut entry = entry;
            entry.due_at = instant_for(until);
            entry.reset_at = Some(until);
            retry_queue.reinsert(entry);
            continue;
        }
        let agent_name = match choice {
            LabAgentChoice::Use(agent) => agent,
            LabAgentChoice::Paused { .. } => primary,
        };

        // Prune dead entries before the liveness check so a recycled PID
        // doesn't cause the issue to be skipped before the spawn-time prune runs.
        prune_dead_entries_for_issue(&full_repo, entry.issue_number).await;

        // Skip if issue is already being worked on by a live process
        if is_issue_claimed(&full_repo, Some(entry.issue_number)).await? {
            log::info!(
                "⏭️  Deferring retry for issue #{}: already claimed by live process",
                entry.issue_number
            );
            // Keep the retry (and its attempt/quota history): the owner may be
            // a temporary lock-only prompt/review session. The eligibility
            // check below still drops it if the issue is no longer actionable
            // once the owner exits.
            retry_queue.reinsert(entry);
            continue;
        }

        if shutting_down() {
            retry_queue.reinsert(entry);
            continue;
        }

        // Validate issue is still open and eligible
        if !github::is_issue_still_eligible(
            &entry.owner,
            &entry.repo,
            &entry.host,
            entry.issue_number,
        )
        .await
        {
            log::info!(
                "⏭️  Skipping retry for issue #{}: no longer eligible (closed or label changed)",
                entry.issue_number
            );
            continue;
        }

        // The eligibility check fails open; don't spawn during shutdown.
        if shutting_down() || low_disk(config) {
            retry_queue.reinsert(entry);
            continue;
        }

        // A Minion that was resumed by hand meanwhile has asked a question. That
        // is no failure to retry, so drop the entry.
        if let Some(minion_id) = waiting_owner(&full_repo, entry.issue_number).await {
            restore_waiting_label(
                &entry.host,
                &entry.owner,
                &entry.repo,
                entry.issue_number,
                &minion_id,
            )
            .await;
            continue;
        }

        // Claim the issue again when `gru do` will auto-resume a Minion: the
        // failed run restored the ready label, and an auto-resume doesn't
        // claim. A fresh start claims the issue itself, so claiming here
        // would only make it warn about a race. The spawn-failure path below
        // restores the label.
        if resume_agent.is_some() || entry.kind == RetryKind::QuotaWait {
            if let Err(e) = github::claim_issue_via_cli(
                &entry.host,
                &entry.owner,
                &entry.repo,
                entry.issue_number,
                &entry.ready_label,
            )
            .await
            {
                log::warn!(
                    "⚠️  Failed to claim retry issue #{}: {} — re-enqueuing",
                    entry.issue_number,
                    e
                );
                retry_queue.reinsert(entry);
                continue;
            }
        }

        tprintln!(
            "🔄 Retrying issue {}/{}#{} ({} retry, attempt {}): {}",
            entry.owner,
            entry.repo,
            entry.issue_number,
            entry.kind,
            entry.attempt,
            entry.reason
        );

        match spawn_minion(
            config,
            &full_repo,
            &entry.host,
            entry.issue_number,
            agent_name,
        )
        .await
        {
            Ok(child) => {
                children.push(SpawnedChild {
                    child,
                    resumed_minion: None,
                    spawn_meta: Some(SpawnMeta {
                        host: entry.host.clone(),
                        owner: entry.owner.clone(),
                        repo: entry.repo.clone(),

                        issue_number: entry.issue_number,
                        ready_label: entry.ready_label.clone(),
                        spawned_at: Instant::now(),
                        retry_attempt: entry.attempt, // carry through for next failure
                        quota_target: quota_target(agent_name, Some(config)),
                        quota_waits: entry.quota_waits,
                    }),
                });
                dispatched += 1;
                *available -= 1;
            }
            Err(e) => {
                log::warn!(
                    "⚠️  Failed to spawn retry for issue #{}: {} — re-enqueuing",
                    entry.issue_number,
                    e
                );
                // Restore the label so the issue isn't orphaned at gru:in-progress
                // if lab restarts between retry attempts.
                if let Err(re) = github::edit_labels_via_cli(
                    &entry.host,
                    &entry.owner,
                    &entry.repo,
                    entry.issue_number,
                    &[entry.ready_label.as_str()],
                    &[labels::IN_PROGRESS],
                )
                .await
                {
                    log::warn!(
                        "⚠️  Failed to restore labels for retry issue #{}: {}",
                        entry.issue_number,
                        re
                    );
                }
                // Reinsert so a transient spawn failure doesn't permanently drop retry state.
                retry_queue.reinsert(entry);
            }
        }
    }

    Ok(dispatched)
}

/// Log a summary of pending retry queue entries.
fn log_retry_queue_status(retry_queue: &RetryQueue) {
    let entries = retry_queue.pending_entries();
    let (now, wall_now) = (Instant::now(), Utc::now());
    tprintln!("🔄 Retry queue: {} pending", entries.len());
    for entry in entries {
        let left = entry.remaining(now, wall_now);
        let remaining = if left.is_zero() {
            "due now".to_string()
        } else {
            format!("due in {}s", left.as_secs())
        };
        tprintln!(
            "   • {}/{}#{} ({} retry, attempt {}) — {}",
            entry.owner,
            entry.repo,
            entry.issue_number,
            entry.kind,
            entry.attempt,
            remaining
        );
    }
}

/// Prune stale registry entries where worktrees no longer exist.
///
/// Delegates to the shared two-phase pruning in `minion_registry` which
/// checks GitHub PR status before removing entries with open PRs.
async fn prune_stale_entries() -> Result<()> {
    crate::minion_registry::prune_stale_entries().await?;
    Ok(())
}

/// Calculate available slots based on PID liveness of registered Minions
async fn available_slots(max_slots: usize) -> Result<usize> {
    let active_count = with_registry(move |registry| {
        let active = registry
            .list()
            .iter()
            .filter(|(_id, info)| info.is_running())
            .count();
        Ok(active)
    })
    .await?;

    Ok(max_slots.saturating_sub(active_count))
}

/// Clears the recorded PID for entries whose process is no longer alive and
/// transitions them to `Stopped`.
///
/// Only entries that held a PID (i.e. were once running) are touched. Cleanly
/// stopped entries (`pid = None`) are left intact. Preserving the entry (rather
/// than deleting it) keeps session/worktree metadata available for potential
/// resume: if the worktree still exists, `check_existing_minions` will offer a
/// `Resumable` path instead of forcing a fully fresh start. Called before
/// spawning a new Minion to prevent `check_existing_minions` from treating
/// recycled PIDs as live processes. Errors are logged and ignored —
/// a failed prune is non-fatal since the spawn will still proceed.
async fn prune_dead_entries_for_issue(repo: &str, issue_number: u64) {
    let repo = repo.to_string();
    if let Err(e) = with_registry(move |registry| {
        let dead: Vec<String> = registry
            .find_by_issue(&repo, issue_number)
            .into_iter()
            .filter(|(_, info)| info.pid.is_some() && !info.is_running())
            .map(|(id, _)| id)
            .collect();
        if !dead.is_empty() {
            log::info!(
                "Clearing dead PIDs for {} registry entries for issue #{}",
                dead.len(),
                issue_number
            );
            for id in &dead {
                registry.update(id, |info| {
                    info.clear_pid();
                    info.mode = MinionMode::Stopped;
                    info.last_activity = Utc::now();
                })?;
            }
        }
        Ok(())
    })
    .await
    {
        log::warn!(
            "⚠️  Failed to prune dead registry entries for issue #{}: {}",
            issue_number,
            e
        );
    }
}

async fn is_issue_claimed(repo: &str, issue_number: Option<u64>) -> Result<bool> {
    let Some(issue_number) = issue_number else {
        return Ok(false);
    };
    let repo = repo.to_string();
    with_registry(move |registry| {
        let claimed = registry.list().iter().any(|(id, info)| {
            info.repo == repo
                && info.issue == Some(issue_number)
                && info.archived_at.is_none()
                // Terminal entries (Failed/Completed) must never block a new
                // spawn, even if they still carry a PID due to legacy behavior
                // from older versions or other stale/corrupt registry state
                // (issue #879).
                && !info.orchestration_phase.is_terminal()
                // A validated live PID (start-time checked on macOS/Linux, so
                // PID recycling can't fake it), or a held owner lock: a
                // launcher or issue-linked prompt/review that hasn't recorded
                // a PID yet. Without the lock check Lab would claim the issue
                // and leave it in progress with no worker once `gru do`
                // exits as already running (issue #977). `&&` short-circuits:
                // the cheap registry predicates above run first, so the lock
                // probe (filesystem I/O inside the registry closure) only
                // happens for this repo's live, non-terminal entries.
                && (info.is_validated_running()
                    || crate::minion_lock::lock_state(id) == crate::minion_lock::LockState::Owner)
        });
        Ok(claimed)
    })
    .await
}

/// Build a log filename for a minion working on an issue.
///
/// For `github.com` hosts the prefix is omitted; for other hosts (GHE) the
/// hostname is sanitized and prepended to avoid collisions when the same
/// owner/repo exists on multiple hosts.
fn format_log_name(host: &str, repo: &str, issue_number: u64) -> String {
    let safe_host = if host == "github.com" {
        String::new()
    } else {
        let sanitized: String = host
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        format!("{}-", sanitized)
    };
    let safe_repo = repo.replace('/', "-");
    format!("{}{}-issue-{}.log", safe_host, safe_repo, issue_number)
}

/// Open `~/.gru/state/logs/lab.log` as the lab's persistent log, returning its path.
fn open_lab_log(cfg: &crate::config::LabLogsConfig) -> Result<PathBuf> {
    let path = crate::lab_log::logs_dir()?.join(crate::lab_log::LAB_LOG_FILE_NAME);
    let max_bytes = cfg.lab_log_max_size_mb.saturating_mul(1024 * 1024);
    crate::lab_log::init(path.clone(), max_bytes, cfg.lab_log_max_files)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    Ok(path)
}

/// Delete per-Minion worker logs older than `retention_days`, skipping the
/// logs of Minions whose process is still alive. Best-effort: errors are
/// logged and never stop the lab.
async fn prune_old_minion_logs(retention_days: u64) {
    if retention_days == 0 {
        return;
    }
    let minions = match with_registry(|reg| Ok(reg.list())).await {
        Ok(m) => m,
        Err(e) => {
            // Without the registry we can't tell which Minions are running,
            // so skip pruning rather than risk deleting a live log.
            log::warn!("⚠️  Skipping old log cleanup: {:#}", e);
            return;
        }
    };
    let mut protected = crate::lab_log::ProtectedLogs::new();
    for (id, info) in &minions {
        if info.is_running() {
            protected.add_minion(id, &info.repo, info.issue);
        }
    }

    let result = tokio::task::spawn_blocking(move || -> Result<usize> {
        let dir = crate::lab_log::logs_dir()?;
        let retention = Duration::from_secs(retention_days.saturating_mul(86_400));
        Ok(crate::lab_log::prune_minion_logs(
            &dir,
            retention,
            &protected,
            std::time::SystemTime::now(),
        )?)
    })
    .await;
    match result {
        Ok(Ok(0)) => {}
        Ok(Ok(n)) => tprintln!(
            "🧹 Removed {} Minion log(s) older than {} days",
            n,
            retention_days
        ),
        Ok(Err(e)) => log::warn!("⚠️  Failed to clean up old Minion logs: {:#}", e),
        Err(e) => log::warn!("⚠️  Old log cleanup task panicked: {}", e),
    }
}

/// Create the log directory and open a log file, returning cloned handles for
/// stdout and stderr redirection.
///
/// The returned `PathBuf` is the resolved log file path (for display purposes).
async fn setup_log_file(log_name: &str) -> Result<(std::fs::File, std::fs::File, PathBuf)> {
    let log_dir = crate::lab_log::logs_dir().context("Failed to determine log directory")?;
    tokio::fs::create_dir_all(&log_dir)
        .await
        .with_context(|| format!("Failed to create log directory: {}", log_dir.display()))?;

    let log_path = log_dir.join(log_name);
    // Opens under the logs-dir lock and refreshes the mtime, so a concurrent
    // startup prune (from this or another lab) can't unlink it (issue #986).
    let log_file = {
        let dir = log_dir.clone();
        let name = log_name.to_string();
        tokio::task::spawn_blocking(move || crate::lab_log::open_worker_log(&dir, &name))
            .await
            .context("Log open task panicked")?
            .with_context(|| format!("Failed to open log file: {}", log_path.display()))?
    };
    let stdout_file = log_file
        .try_clone()
        .context("Failed to clone log file handle")?;
    let stderr_file = log_file;

    Ok((stdout_file, stderr_file, log_path))
}

/// Spawn a command as a background process with stdin null and stdout/stderr
/// redirected to the given file handles.
///
/// Gives the child its own session (setsid) so Ctrl-C doesn't propagate, waits
/// briefly for immediate failures, and returns the child handle.
async fn spawn_background_cmd(
    mut cmd: tokio::process::Command,
    stdout_file: std::fs::File,
    stderr_file: std::fs::File,
    description: &str,
) -> Result<Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    // Hand the worker the ports this lab has learned (issue #938).
    crate::github::forward_gh_endpoints(cmd.as_std_mut());

    // Give the child its own session so SIGINT from Ctrl-C (sent to the terminal's
    // foreground process group) is not delivered to the child. This allows the lab
    // to shut down without killing running Minions.
    #[cfg(unix)]
    // SAFETY: pre_exec closures run in the child after fork(). setsid() is
    // async-signal-safe, so this is safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn {}", description))?;

    // Give the process a moment to fail if there are startup issues.
    // This prevents phantom slot occupancy from processes that immediately fail.
    tokio::time::sleep(Duration::from_millis(100)).await;

    if let Ok(Some(status)) = child.try_wait() {
        anyhow::bail!(
            "{} exited immediately with status: {:?}",
            description,
            status
        );
    }

    Ok(child)
}

/// Startup lines listing each monitored repo with the agent new Minions in it
/// will use (`[repos."<spec>"] agent`, else `[agent] default`).
fn monitored_repo_lines(config: &LabConfig) -> Vec<String> {
    config
        .daemon
        .repos
        .iter()
        .map(|spec| {
            let agent = match parse_repo_entry_with_hosts(spec, &config.github_hosts) {
                Some((host, owner, repo)) => config.default_agent_for_repo(&host, &owner, &repo),
                None => config.agent.default.as_str(),
            };
            format!("  • {} (agent: {})", spec, agent)
        })
        .collect()
}

/// Builds the `gru do <issue_ref> --agent <agent_name>` command lab spawns for
/// a Minion, without touching the filesystem or actually spawning it.
///
/// Split out from `spawn_minion` so the `--agent` and `GRU_CONFIG_PATH`
/// handoff can be asserted on directly in tests, independent of process
/// spawning and log-file setup.
fn build_do_command(
    exe: &Path,
    issue_ref: &str,
    agent_name: &str,
    config_path: Option<&Path>,
) -> tokio::process::Command {
    // Remove TMUX/TMUX_PANE so the child doesn't inherit the lab's tmux session —
    // otherwise TmuxGuard renames arbitrary windows in the parent's tmux.
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("do")
        .arg(issue_ref)
        // Pass the configured default explicitly so the spawned `gru do` process
        // is not left to re-derive it from ~/.gru/config.toml, which may differ
        // from the config lab was started with (e.g. via `gru lab --config`).
        .arg("--agent")
        .arg(agent_name)
        // Tells the worker to defer gru:failed labeling so lab's retry queue can fire.
        // See labels::{GRU_RETRY_PARENT_ENV, GRU_RETRY_PARENT_VALUE}.
        .env(
            crate::labels::GRU_RETRY_PARENT_ENV,
            crate::labels::GRU_RETRY_PARENT_VALUE,
        )
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");
    match config_path {
        Some(path) => {
            cmd.env(crate::labels::GRU_CONFIG_PATH_ENV, path);
        }
        // Explicitly remove rather than leaving unset: lab's own process may have
        // inherited GRU_CONFIG_PATH from its parent shell, and without an explicit
        // --config it must not pass that along to a child it doesn't control.
        None => {
            cmd.env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        }
    }
    cmd
}

/// Spawn a Minion to work on an issue using the `gru do` command.
///
/// Returns the child process handle for lifecycle tracking.
async fn spawn_minion(
    config: &LabConfig,
    repo: &str,
    host: &str,
    issue_number: u64,
    agent_name: &str,
) -> Result<Child> {
    // The callers release their claim and keep a retry queued.
    if low_disk(config) {
        anyhow::bail!("not enough disk space");
    }

    // Build from the reachable endpoint (as adopt does) so the worker, which
    // re-parses this URL, keeps any port this process has learned.
    let issue_ref = crate::github::build_issue_url_with_host(
        repo,
        &crate::github::gh_endpoint(host),
        issue_number,
    )
    .with_context(|| format!("Invalid repo format: '{}'", repo))?;

    let exe = gru_exe().context("Failed to get current executable path")?;
    let log_name = format_log_name(host, repo, issue_number);
    let (stdout_file, stderr_file, log_path) = setup_log_file(&log_name).await?;

    let cmd = build_do_command(
        &exe,
        &issue_ref,
        agent_name,
        lab_config_path().map(|p| p.as_path()),
    );

    let child = spawn_background_cmd(
        cmd,
        stdout_file,
        stderr_file,
        &format!("gru do {}", issue_ref),
    )
    .await?;

    tprintln!("📝 Log: {}", log_path.display());

    Ok(child)
}

/// Builds the `gru resume <minion_id>` command lab spawns to resume a Minion,
/// without touching the filesystem or actually spawning it. Split out from
/// `spawn_resume` for the same testability reason as `build_do_command`.
fn build_resume_command(
    exe: &Path,
    minion_id: &str,
    config_path: Option<&Path>,
) -> tokio::process::Command {
    // Remove TMUX/TMUX_PANE so the child doesn't inherit the lab's tmux session —
    // otherwise TmuxGuard renames arbitrary windows in the parent's tmux.
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("resume")
        .arg(minion_id)
        // Explicitly remove GRU_RETRY_PARENT even if it was set in the shell that
        // launched lab. Resume failures keep eager gru:failed labeling: lab's
        // reap_children skips handle_failed_exit for resume children (spawn_meta: None),
        // so deferring without a retry handler would leave the issue stuck at
        // gru:in-progress. Wiring resume into the retry queue is a separate issue.
        .env_remove(crate::labels::GRU_RETRY_PARENT_ENV)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");
    match config_path {
        Some(path) => {
            cmd.env(crate::labels::GRU_CONFIG_PATH_ENV, path);
        }
        // See build_do_command: don't leave a stale inherited value in place.
        None => {
            cmd.env_remove(crate::labels::GRU_CONFIG_PATH_ENV);
        }
    }
    cmd
}

/// The `gru` to spawn for a resume. Tests can replace it.
fn gru_exe() -> std::io::Result<PathBuf> {
    #[cfg(test)]
    if let Some(exe) = std::env::var_os("GRU_TEST_EXE") {
        return Ok(exe.into());
    }
    std::env::current_exe()
}

/// Spawn a resume for an existing Minion using `gru resume <minion_id>`.
/// Returns the child process handle for lifecycle tracking.
///
/// Deliberately does not take an `agent_name`/`--agent` argument: `gru resume`
/// looks up the Minion's originally-recorded agent from the registry, not
/// from config, so there's nothing here for `agent.default` to override.
async fn spawn_resume(minion_id: &str) -> Result<Child> {
    let exe = gru_exe().context("Failed to get current executable path")?;
    let log_name = resume_log_name(minion_id);
    let (stdout_file, stderr_file, log_path) = setup_log_file(&log_name).await?;

    let cmd = build_resume_command(&exe, minion_id, lab_config_path().map(|p| p.as_path()));

    let child = spawn_background_cmd(
        cmd,
        stdout_file,
        stderr_file,
        &format!("gru resume {}", minion_id),
    )
    .await?;

    tprintln!("📝 Log: {}", log_path.display());

    Ok(child)
}

/// Fallback issue listing using gh CLI with basic label filter.
/// Used when the primary `list_ready_issues_via_cli` call fails.
/// Uses a simpler gh CLI invocation with just the label filter.
async fn fallback_list_issues(
    owner: &str,
    repo: &str,
    host: &str,
    label: &str,
) -> Result<Vec<github::CandidateIssue>> {
    let repo_full = github::repo_slug(owner, repo);
    let mut cmd = github::gh_cli_command(host);
    cmd.args([
        "issue",
        "list",
        "--repo",
        &repo_full,
        "--label",
        label,
        "--state",
        "open",
        "--json",
        "number,body,labels",
        "--limit",
        "100",
    ]);
    let output = github::output_unless_shutdown(cmd)
        .await
        .context("Failed to execute gh issue list command")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("gh issue list failed for {}: {}", repo_full, stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let issues: Vec<serde_json::Value> =
        serde_json::from_str(&stdout).context("Failed to parse gh issue list output")?;

    let filtered: Vec<github::CandidateIssue> = issues
        .into_iter()
        .filter(|issue| {
            let label_names: Vec<String> = issue["labels"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|l| l["name"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            !labels::has_label(&label_names, labels::BLOCKED)
                && !labels::has_label(&label_names, labels::WAITING)
                && !labels::has_label(&label_names, labels::IN_PROGRESS)
        })
        .filter_map(|issue| {
            let number = issue["number"].as_u64()?;
            let body = issue["body"].as_str().map(String::from);
            let labels = issue["labels"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|l| {
                            l["name"].as_str().map(|n| github::IssueLabel {
                                name: n.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(github::CandidateIssue {
                number,
                body,
                labels,
            })
        })
        .collect();

    Ok(filtered)
}

/// Scan for issues stuck at `gru:in-progress` with no live Minion and reset them.
///
/// For each configured repo, queries GitHub for open `gru:in-progress` issues, then
/// cross-checks against the local Minion registry. Issues with no live Minion *and*
/// whose `updatedAt` is older than `recovery_threshold_mins` are reset to the
/// configured daemon pickup label (`daemon.label`) with an explanatory comment so
/// the lab can retry them.
///
/// When an issue has already been reset `max_resets` times within the configured
/// window, the next qualifying detection escalates it to `gru:blocked` instead,
/// preventing infinite thrash loops. When the tracker sees a previously-escalated
/// issue back in `gru:in-progress` (indicating a human cleared `gru:blocked`),
/// the history for that issue is reset.
///
/// Per-repo and per-issue errors are logged as warnings and do not abort the scan.
async fn recover_stuck_in_progress_issues(
    config: &crate::config::LabConfig,
    tracker: &mut RecoveryTracker,
) -> Result<()> {
    let threshold_mins = i64::try_from(config.daemon.recovery_threshold_mins)
        .context("daemon.recovery_threshold_mins exceeds the maximum supported value")?;
    let threshold = chrono::Duration::minutes(threshold_mins);

    let max_resets = config.daemon.auto_recovery.max_resets;
    let window_secs = config
        .daemon
        .auto_recovery
        .window_hours
        .checked_mul(3600)
        .context("auto_recovery.window_hours overflow")?;
    let window = Duration::from_secs(window_secs);

    // Prune stale tracker entries once per scan to bound in-memory state.
    if max_resets > 0 {
        tracker.prune(window);
    }

    for repo_spec in &config.daemon.repos {
        if shutting_down() {
            log::info!("Recovery scan: shutdown requested, stopping");
            return Ok(());
        }

        let Some((host, owner, repo)) =
            crate::config::parse_repo_entry_with_hosts(repo_spec, &config.github_hosts)
        else {
            log::warn!(
                "⚠️  Recovery scan: could not parse repo spec '{}'",
                repo_spec
            );
            continue;
        };

        let full_repo = crate::github::repo_slug(&owner, &repo);
        // Include the host in the tracker key so multi-host daemons don't
        // collide across instances with the same owner/repo slug.
        let tracker_key = format!("{}/{}", host, full_repo);

        let in_progress = match github::list_in_progress_issues_via_cli(&host, &owner, &repo).await
        {
            Ok(issues) => issues,
            Err(e) => {
                log::warn!(
                    "⚠️  Recovery scan: failed to list in-progress issues for {}: {:#}",
                    repo_spec,
                    e
                );
                continue;
            }
        };

        for issue in in_progress {
            if shutting_down() {
                log::info!("Recovery scan: shutdown requested, stopping");
                return Ok(());
            }

            // If this issue was previously escalated to gru:blocked but is now back
            // in gru:in-progress, a human cleared gru:blocked and it was picked up
            // again. Clear the history so it gets a fresh slate.
            if tracker.is_escalated(&tracker_key, issue.number) {
                tprintln!(
                    "♻️  Recovery: issue #{} in {} is back in-progress after escalation — \
                     clearing reset history",
                    issue.number,
                    repo_spec,
                );
                tracker.clear(&tracker_key, issue.number);
            }

            // Only reset if the issue has been in-progress for longer than the threshold.
            let age = chrono::Utc::now().signed_duration_since(issue.updated_at);
            if age < threshold {
                log::debug!(
                    "Recovery scan: skipping issue #{} in {} — only {}m old (threshold: {}m)",
                    issue.number,
                    repo_spec,
                    age.num_minutes(),
                    config.daemon.recovery_threshold_mins,
                );
                continue;
            }

            // Prune stale registry entries before checking, to avoid PID-recycled
            // entries masking an orphaned issue.
            prune_dead_entries_for_issue(&full_repo, issue.number).await;

            // If a live Minion holds this issue, skip it.
            match is_issue_claimed(&full_repo, Some(issue.number)).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    log::warn!(
                        "⚠️  Recovery scan: could not check claim status for {}/issues/{}: {:#}",
                        repo_spec,
                        issue.number,
                        e
                    );
                    continue;
                }
            }

            // A Minion waiting out a quota pause owns the issue with no
            // process running (a direct resume that stopped on quota keeps
            // gru:in-progress). That's an intentional wait, not orphaned work:
            // the resume scan picks it up after the reset, and repeated quota
            // stops are bounded by MAX_CONSECUTIVE_QUOTA_WAITS. Counting it
            // here would escalate to gru:blocked after a few long pauses.
            if let Some(owner) = quota_paused_owner(&full_repo, issue.number).await {
                log::debug!(
                    "Recovery scan: skipping issue #{} in {} — owned by quota-paused Minion {}",
                    issue.number,
                    repo_spec,
                    owner
                );
                continue;
            }

            // A Minion that asked a question owns the issue too. It should be
            // labeled gru:waiting, so that label change must have failed.
            if let Some(minion_id) = waiting_owner(&full_repo, issue.number).await {
                restore_waiting_label(&host, &owner, &repo, issue.number, &minion_id).await;
                continue;
            }

            // The claim check above may have run during a cancelled retry;
            // don't reset or escalate labels once shutdown has begun.
            if shutting_down() {
                log::info!("Recovery scan: shutdown requested, stopping");
                return Ok(());
            }

            // Record this reset and check whether we've exceeded the threshold.
            // When max_resets == 0, escalation is disabled — always reset.
            let reset_count = if max_resets > 0 {
                tracker.record_reset(&tracker_key, issue.number, window)
            } else {
                0
            };

            if max_resets > 0 && reset_count > max_resets as usize {
                // Too many resets within the window — escalate to gru:blocked.
                tprintln!(
                    "🚫 Recovery: escalating issue #{} in {} to {} after {} stuck detections \
                     in {}h (stuck for {}m)",
                    issue.number,
                    repo_spec,
                    labels::BLOCKED,
                    reset_count,
                    config.daemon.auto_recovery.window_hours,
                    age.num_minutes(),
                );

                if let Err(e) = github::edit_labels_via_cli(
                    &host,
                    &owner,
                    &repo,
                    issue.number,
                    &[labels::BLOCKED],
                    &[labels::IN_PROGRESS, labels::DONE],
                )
                .await
                {
                    log::warn!(
                        "⚠️  Recovery scan: failed to escalate labels for {}/issues/{}: {:#}",
                        repo_spec,
                        issue.number,
                        e
                    );
                    // Undo the counter increment so a transient API failure does
                    // not permanently advance the reset count.
                    tracker.remove_last_reset(&tracker_key, issue.number);
                    continue;
                }

                tracker.mark_escalated(&tracker_key, issue.number);

                let ready_label = &config.daemon.label;
                let comment = format!(
                    "🚫 Gru auto-recovery: issue has been detected stuck {} time(s) within \
                     {}h and is still not making forward progress. Escalating to `{}` — \
                     human review needed.\n\n\
                     To re-enable automatic retries: remove the `{}` label and \
                     re-add `{}`. The reset counter will clear once the issue \
                     is picked up again.",
                    reset_count,
                    config.daemon.auto_recovery.window_hours,
                    labels::BLOCKED,
                    labels::BLOCKED,
                    ready_label,
                );
                if let Err(e) =
                    github::post_comment_via_cli(&host, &owner, &repo, issue.number, &comment).await
                {
                    log::warn!(
                        "⚠️  Recovery scan: failed to post escalation comment on \
                         {}/issues/{}: {:#}",
                        repo_spec,
                        issue.number,
                        e
                    );
                }
            } else {
                // Within limit — reset to the configured pickup label.
                let ready_label = &config.daemon.label;
                let reset_suffix = if max_resets > 0 {
                    format!(" (reset #{} of {})", reset_count, max_resets)
                } else {
                    String::new()
                };
                tprintln!(
                    "🔄 Recovery: resetting orphaned in-progress issue #{} in {} to {} \
                     (stuck for {}m{})",
                    issue.number,
                    repo_spec,
                    ready_label,
                    age.num_minutes(),
                    reset_suffix,
                );

                if let Err(e) = github::edit_labels_via_cli(
                    &host,
                    &owner,
                    &repo,
                    issue.number,
                    &[ready_label.as_str()],
                    &[labels::IN_PROGRESS],
                )
                .await
                {
                    log::warn!(
                        "⚠️  Recovery scan: failed to reset labels for {}/issues/{}: {:#}",
                        repo_spec,
                        issue.number,
                        e
                    );
                    // Undo the counter increment so a transient API failure does
                    // not permanently advance the reset count.
                    tracker.remove_last_reset(&tracker_key, issue.number);
                    continue;
                }

                let comment = format!(
                    "⚠️ Gru auto-recovery: issue was stuck at `gru:in-progress` with no live \
                     Minion process. Resetting to `{}` so it can be retried{}.",
                    ready_label, reset_suffix,
                );
                if let Err(e) =
                    github::post_comment_via_cli(&host, &owner, &repo, issue.number, &comment).await
                {
                    log::warn!(
                        "⚠️  Recovery scan: failed to post comment on {}/issues/{}: {:#}",
                        repo_spec,
                        issue.number,
                        e
                    );
                }
            }
        }
    }

    Ok(())
}

/// Scan all configured repos for open PRs labelled `gru:auto-merge` that have no
/// live Minion monitoring them, and queue `--auto` merge when all deterministic
/// readiness checks pass.
///
/// This handles PRs that were labelled outside of `gru do` (e.g., by a human or
/// a Minion that has since exited) and whose label therefore has no consumer.
///
/// When the repo has a `MERGE_POLICY.md` (or the PR changes one), the PR is
/// routed through the merge judge so the policy is honored; otherwise the
/// deterministic checks alone decide, as before.
///
/// Per-repo and per-PR errors are logged as warnings and do not abort the scan.
async fn sweep_orphaned_auto_merge_prs(
    config: &LabConfig,
    judge_states: &mut HashMap<String, JudgeState>,
) {
    for repo_spec in &config.daemon.repos {
        if shutting_down() {
            log::info!("Auto-merge sweep: shutdown requested, stopping");
            return;
        }

        let Some((host, owner, repo)) =
            parse_repo_entry_with_hosts(repo_spec, &config.github_hosts)
        else {
            log::warn!(
                "⚠️  Auto-merge sweep: could not parse repo spec '{}'",
                repo_spec
            );
            continue;
        };

        let prs = match github::list_auto_merge_prs(&host, &owner, &repo).await {
            Ok(prs) => prs,
            Err(e) => {
                log::warn!(
                    "⚠️  Auto-merge sweep: failed to list auto-merge PRs for {}: {:#}",
                    repo_spec,
                    e
                );
                continue;
            }
        };

        // Don't skip an empty listing: removing the last gru:auto-merge label
        // in a repo must still reconcile PRs Gru queued or escalated.
        let full_repo = github::repo_slug(&owner, &repo);

        // A PR missing from this list may have lost its gru:auto-merge opt-in,
        // closed, or just fallen past the listing's 100-PR limit. For PRs Gru
        // has a merge pending or queued for, check live state instead of
        // assuming: cancel only if authorization was really withdrawn, and
        // keep the state while the merge is still legitimately pending.
        let repo_key_prefix = format!("{host}/{full_repo}#");
        let listed_keys: HashSet<String> = prs
            .iter()
            .map(|pr| sweep_judge_key(&host, &full_repo, pr.number))
            .collect();
        let missing: Vec<String> = judge_states
            .iter()
            .filter(|(key, state)| {
                key.starts_with(&repo_key_prefix)
                    && (state.has_pending_merge()
                        || state.has_pending_escalation()
                        || state.has_pending_cancel())
                    && !listed_keys.contains(key.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in &missing {
            let Some(pr_number) = key.rsplit('#').next().map(str::to_string) else {
                continue;
            };
            if let Some(state) = judge_states.get_mut(key) {
                merge_judge::revoke_pending_merge_if_withdrawn(
                    &host, &owner, &repo, &pr_number, state,
                )
                .await;
                // An escalation whose GitHub-merge cancel (or label/comment)
                // failed must still be retried after the opt-in is removed:
                // the PR could otherwise still merge on GitHub's side.
                merge_judge::retry_pending_escalation(
                    &host, &owner, &repo, &pr_number, None, state,
                )
                .await;
                // A cancel that failed (e.g. after a failed policy lookup)
                // must be retried even after the opt-in is removed.
                merge_judge::retry_pending_cancel(&host, &owner, &repo, &pr_number, state).await;
            }
        }

        // Drop judge state for PRs that are no longer open auto-merge PRs.
        retain_sweep_judge_states(judge_states, &repo_key_prefix, &listed_keys);

        if prs.is_empty() {
            continue;
        }

        // Loaded lazily by the first ready PR that needs it, then reused.
        let mut repo_policy: Option<Result<Option<merge_judge::MergePolicy>, String>> = None;

        for pr in &prs {
            if shutting_down() {
                log::info!("Auto-merge sweep: shutdown requested, stopping");
                return;
            }

            // Skip if a live Minion is already monitoring this PR.
            if is_pr_monitored_by_live_minion(
                &full_repo,
                pr.number,
                &pr.base_ref_name,
                &pr.head_ref_oid,
            )
            .await
            {
                log::debug!(
                    "Auto-merge sweep: skipping PR #{} in {} — live Minion is monitoring it",
                    pr.number,
                    repo_spec,
                );
                // Finish cancel/escalation work left from before the Minion
                // took over (e.g. a handoff whose cancel failed). A merge the
                // sweep queued is withdrawn: the Minion judges the PR itself
                // and the sweep's approval must not merge it meanwhile.
                let key = sweep_judge_key(&host, &full_repo, pr.number);
                let pr_num = pr.number.to_string();
                if let Some(state) = judge_states.get_mut(&key) {
                    if state.has_pending_merge() {
                        merge_judge::withdraw_approval(&host, &owner, &repo, &pr_num, state).await;
                    } else {
                        merge_judge::retry_pending_cancel(&host, &owner, &repo, &pr_num, state)
                            .await;
                    }
                    merge_judge::retry_pending_escalation(
                        &host, &owner, &repo, &pr_num, None, state,
                    )
                    .await;
                }
                // A stopped Minion (e.g. one that queued GitHub auto-merge and
                // completed before the repo gained a policy) has no monitor
                // and, after a restart, no state here. Nothing would check a
                // merge GitHub still has active, so reconcile it like an
                // unjudged one: cancelled where a policy applies or the PR
                // changes a policy file, left alone otherwise.
                if !is_pr_minion_running(&full_repo, pr.number).await {
                    let state = judge_states.entry(key).or_default();
                    sweep_cancel_unready_merge(
                        config,
                        &host,
                        &owner,
                        &repo,
                        &pr_num,
                        &mut repo_policy,
                        state,
                    )
                    .await;
                    // Nor is any monitor left to escalate (or report) a
                    // policy-file change: do it here, ready or not.
                    merge_judge::protect_policy_change_at(
                        &host,
                        &owner,
                        &repo,
                        &pr_num,
                        &pr.head_ref_oid,
                        &pr.base_ref_name,
                        config.merge.policy_mode == PolicyMode::Observe,
                        merge_judge::minion_id_from_branch(&pr.head_ref_name),
                        state,
                    )
                    .await;
                }
                continue;
            }

            let pr_num_str = pr.number.to_string();
            let judge_key = sweep_judge_key(&host, &full_repo, pr.number);

            // Finish an escalation whose label or comment failed on an
            // earlier sweep, before the label check below skips the PR.
            if let Some(state) = judge_states.get_mut(&judge_key) {
                if state.has_pending_escalation() {
                    merge_judge::retry_pending_escalation(
                        &host,
                        &owner,
                        &repo,
                        &pr_num_str,
                        merge_judge::minion_id_from_branch(&pr.head_ref_name),
                        state,
                    )
                    .await;
                    // `pr.labels` predates the retry, which may just have
                    // applied gru:needs-human-review. Don't act on stale
                    // labels: the next sweep lists them fresh.
                    continue;
                }
            }

            // Skip if gru:needs-human-review is present.
            let has_hold = pr
                .labels
                .iter()
                .any(|l| l.name == labels::NEEDS_HUMAN_REVIEW);
            if has_hold {
                // A human hold must also stop a merge GitHub would still run:
                // one Gru queued, or one left from before a Lab restart (no
                // local state). Observe mode takes no action.
                let state = judge_states.entry(judge_key.clone()).or_default();
                // Use the per-sweep policy if already loaded; otherwise the
                // reconcile looks it up only if GitHub has a merge to cancel.
                let policy_applies = match &repo_policy {
                    Some(Ok(p)) => Some(p.is_some()),
                    Some(Err(_)) => Some(true),
                    None => None,
                };
                merge_judge::reconcile_held_merge(
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    config.merge.policy_mode == PolicyMode::Observe,
                    policy_applies,
                    state,
                )
                .await;
                log::debug!(
                    "Auto-merge sweep: skipping PR #{} in {} — has gru:needs-human-review",
                    pr.number,
                    repo_spec,
                );
                continue;
            }
            // The judge labeled this PR earlier and a human has since removed
            // the hold: reset so the judge re-evaluates with a fresh budget.
            if let Some(state) = judge_states.get_mut(&judge_key) {
                if state.label_was_applied() {
                    state.mark_escalation_cleared();
                }
            }

            // Check deterministic merge readiness.
            let crate::merge_readiness::ReadinessAtHead {
                readiness,
                head_sha: readiness_head,
            } = match crate::merge_readiness::check_merge_readiness_with_head(
                &host, &owner, &repo, pr.number,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    log::warn!(
                        "⚠️  Auto-merge sweep: failed to check readiness for PR #{} in {}: {:#}",
                        pr.number,
                        repo_spec,
                        e
                    );
                    // Unknown readiness: no verdict covers the PR, so don't
                    // leave a GitHub merge (e.g. from before a restart) active.
                    let state = judge_states.entry(judge_key.clone()).or_default();
                    sweep_cancel_unready_merge(
                        config,
                        &host,
                        &owner,
                        &repo,
                        &pr_num_str,
                        &mut repo_policy,
                        state,
                    )
                    .await;
                    continue;
                }
            };

            // Readiness data can be briefly cached. Only trust it for the
            // head listed at the start of this sweep, which is the head the
            // judge and the merge are pinned to.
            if readiness_head != pr.head_ref_oid {
                log::info!(
                    "Auto-merge sweep: PR #{} in {} readiness was for {}, head is {}; re-checking next sweep",
                    pr.number,
                    repo_spec,
                    readiness_head,
                    pr.head_ref_oid,
                );
                // The head moved and hasn't been checked or judged yet; an
                // auto-merge left active would merge it unjudged.
                let state = judge_states.entry(judge_key.clone()).or_default();
                sweep_cancel_unready_merge(
                    config,
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    &mut repo_policy,
                    state,
                )
                .await;
                continue;
            }

            if !readiness.is_ready() {
                log::debug!(
                    "Auto-merge sweep: PR #{} in {} not ready ({})",
                    pr.number,
                    repo_spec,
                    readiness,
                );
                // Not ready because of CI, review, or draft status: no
                // approval covers it, so a queue entry or auto-merge left
                // from earlier (or from before a restart) must not merge it.
                // Conflicts / "mergeable still computing" alone don't
                // withdraw an approval Gru holds for this exact head and
                // base: GitHub's queue rejects conflicts itself, and a
                // transient unknown mustn't dequeue a healthy PR. Without
                // such an approval (e.g. after a restart), nothing covers a
                // GitHub merge that may be active, so reconcile it.
                let withdraws_approval =
                    !readiness.ci_passing || !readiness.review_approved || !readiness.not_draft;
                let approved_here = judge_states
                    .get(&judge_key)
                    .is_some_and(|s| s.pending_merge_covers(&pr.head_ref_oid, &pr.base_ref_name));
                if !withdraws_approval && approved_here {
                    // The approval stands only if nothing else withdrew it
                    // (hold, opt-in, feedback the judge hasn't seen).
                    if let Some(state) = judge_states.get_mut(&judge_key) {
                        merge_judge::revoke_pending_merge_if_withdrawn(
                            &host,
                            &owner,
                            &repo,
                            &pr_num_str,
                            state,
                        )
                        .await;
                    }
                    continue;
                }
                let state = judge_states.entry(judge_key.clone()).or_default();
                sweep_cancel_unready_merge(
                    config,
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    &mut repo_policy,
                    state,
                )
                .await;
                // A policy-file change needs a human whether or not the PR
                // is ready yet: label (or report) it now.
                merge_judge::protect_policy_change_at(
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    &pr.head_ref_oid,
                    &pr.base_ref_name,
                    config.merge.policy_mode == PolicyMode::Observe,
                    merge_judge::minion_id_from_branch(&pr.head_ref_name),
                    state,
                )
                .await;
                continue;
            }

            // A judge run can take minutes. Take this PR's state out of the
            // map so the other PRs' pending merges can be reconciled (hold
            // added, opt-in removed, head moved) on a bounded cadence while
            // it runs, instead of after the whole sweep.
            let mut this_state = judge_states.remove(&judge_key).unwrap_or_default();
            // An unchanged PR doesn't re-run the judge, and its merge retry
            // can be 15 minutes off. Withdraw a queued approval now if, say,
            // a review was requested since.
            merge_judge::revoke_pending_merge_if_withdrawn(
                &host,
                &owner,
                &repo,
                &pr_num_str,
                &mut this_state,
            )
            .await;
            let verdict = with_pending_merge_reconcile(
                sweep_policy_allows_merge(
                    config,
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    &pr.head_ref_oid,
                    &pr.base_ref_name,
                    &mut repo_policy,
                    merge_judge::minion_id_from_branch(&pr.head_ref_name),
                    &mut this_state,
                ),
                judge_states,
            )
            .await;
            let judge_state = judge_states.entry(judge_key.clone()).or_insert(this_state);
            let Some(pending) = verdict else {
                continue;
            };

            // Readiness may have been judged from a cancelled call; don't queue
            // a merge once shutdown has begun.
            if shutting_down() {
                log::info!("Auto-merge sweep: shutdown requested, stopping");
                return;
            }

            if merge_judge::merge_still_blocked(
                &host,
                &owner,
                &repo,
                &pr_num_str,
                &pending,
                pending.direct,
                judge_state,
            )
            .await
            {
                continue;
            }

            // The registry was checked before a judge run that can take
            // minutes. A Minion that adopted or resumed the PR meanwhile owns
            // it now and may have fixes that aren't pushed yet (which the
            // head-SHA pin can't see): leave the merge to its monitor.
            if is_pr_monitored_by_live_minion(
                &full_repo,
                pr.number,
                &pr.base_ref_name,
                &pr.head_ref_oid,
            )
            .await
            {
                log::info!(
                    "Auto-merge sweep: PR #{} in {} was adopted by a Minion during judging; not merging",
                    pr.number,
                    repo_spec,
                );
                // Hand off cleanly: the sweeper's approval (and any queue
                // entry it made) must not merge while the Minion may have
                // unpushed fixes. A failed cancel stays pending and is
                // retried by the owned-PR branch above on later sweeps.
                merge_judge::withdraw_approval(&host, &owner, &repo, &pr_num_str, judge_state)
                    .await;
                continue;
            }

            // A judged merge must not take feedback the judge never saw:
            // comments or COMMENTED reviews added while it ran change no pin
            // and don't clear an approval. Re-judge on the next sweep.
            if pending.direct {
                match merge_judge::comments_unchanged_since_verdict(
                    &host,
                    &owner,
                    &repo,
                    &pr_num_str,
                    judge_state,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        log::info!(
                            "Auto-merge sweep: PR #{} in {} got new comments or reviews during judging; re-judging next sweep",
                            pr.number,
                            repo_spec,
                        );
                        // This may be a retry of a PR already in the merge
                        // queue: dequeue it, not just forget the approval.
                        merge_judge::withdraw_approval(
                            &host,
                            &owner,
                            &repo,
                            &pr_num_str,
                            judge_state,
                        )
                        .await;
                        continue;
                    }
                    Err(e) => {
                        log::warn!(
                            "⚠️  Auto-merge sweep: could not re-check comments on PR #{} in {}: {:#}",
                            pr.number,
                            repo_spec,
                            e
                        );
                        merge_judge::withdraw_approval(
                            &host,
                            &owner,
                            &repo,
                            &pr_num_str,
                            judge_state,
                        )
                        .await;
                        continue;
                    }
                }
            }

            tprintln!(
                "🔀 Auto-merge sweep: {} orphaned PR #{} in {}",
                if pending.direct {
                    "merging"
                } else {
                    "queueing merge for"
                },
                pr.number,
                repo_spec,
            );

            // Only a direct merge went through the judge.
            let judged = pending.direct.then_some(&*judge_state);
            match merge_judge::merge_pr(&host, &owner, &repo, &pr_num_str, &pending, judged).await {
                Ok(merge_judge::MergeOutcome::Queued) => {
                    // Keep the approval so a later sweep re-queues the PR
                    // (same head and base) if GitHub drops it from the queue.
                    tprintln!(
                        "📥 Orphaned PR #{} in {} is in the merge queue",
                        pr.number,
                        repo_spec,
                    );
                    judge_state.set_queued_merge(pending);
                }
                Ok(merge_judge::MergeOutcome::Deferred) => {
                    // Nothing was attempted: keep the approval (not a failure).
                    judge_state.set_queued_merge(pending);
                }
                Ok(merge_judge::MergeOutcome::ApprovalOutdated) => {
                    merge_judge::withdraw_superseded_approval(
                        &host,
                        &owner,
                        &repo,
                        &pr_num_str,
                        &pending,
                        judge_state,
                    )
                    .await;
                }
                Ok(outcome) => {
                    judge_state.clear_pending_merge();
                    // A cancel that failed before this approval is obsolete:
                    // retrying it would undo the merge just authorized.
                    judge_state.note_cancel_result(true);
                    tprintln!(
                        "✅ {} orphaned PR #{} in {}",
                        if outcome == merge_judge::MergeOutcome::Merged {
                            "Merged"
                        } else {
                            "Auto-merge queued for"
                        },
                        pr.number,
                        repo_spec,
                    );
                }
                Err(e) => {
                    log::warn!(
                        "⚠️  Auto-merge sweep: merge failed for PR #{} in {}: {:#}",
                        pr.number,
                        repo_spec,
                        e,
                    );
                    // Judge-approved (direct): retry the merge on later sweeps
                    // while the PR is unchanged, without re-judging. A blocked
                    // merge is remembered either way, so it isn't tried again
                    // until something changes.
                    let approved = pending.direct;
                    let blocked = judge_state.note_merge_failure(pending, &e, approved);
                    if !blocked
                        && !approved
                        && !judge_state.has_pending_cancel()
                        && !judge_state.has_pending_escalation()
                    {
                        judge_states.remove(&judge_key);
                    }
                }
            }
        }
    }
}

/// How often pending merges of other PRs are re-checked while the sweeper
/// waits on a judge run.
const SWEEP_PENDING_MERGE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Drive `fut` (a judge run) to completion, reconciling every pending merge
/// in `states` each [`SWEEP_PENDING_MERGE_CHECK_INTERVAL`] meanwhile.
async fn with_pending_merge_reconcile<F: std::future::Future>(
    fut: F,
    states: &mut HashMap<String, JudgeState>,
) -> F::Output {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return out,
            _ = tokio::time::sleep(SWEEP_PENDING_MERGE_CHECK_INTERVAL) => {
                reconcile_pending_merges(states).await;
            }
        }
    }
}

/// Drop judge state for PRs of this repo that are no longer listed, unless
/// retry work (a pending merge, escalation, or failed cancel) must outlive
/// the listing. Other repos' state is untouched.
fn retain_sweep_judge_states(
    judge_states: &mut HashMap<String, JudgeState>,
    repo_key_prefix: &str,
    listed_keys: &HashSet<String>,
) {
    judge_states.retain(|key, state| {
        state.has_pending_merge()
            || state.has_pending_escalation()
            || state.has_pending_cancel()
            || !key.starts_with(repo_key_prefix)
            || listed_keys.contains(key.as_str())
    });
}

/// Withdraw any pending merge whose authorization is gone (see
/// [`merge_judge::revoke_pending_merge_if_withdrawn`]), and retry failed
/// escalation steps and cancels.
async fn reconcile_pending_merges(states: &mut HashMap<String, JudgeState>) {
    for (key, state) in states.iter_mut() {
        if !state.has_pending_merge()
            && !state.has_pending_cancel()
            && !state.has_pending_escalation()
        {
            continue;
        }
        let Some((host, owner, repo, pr)) = parse_sweep_judge_key(key) else {
            continue;
        };
        merge_judge::revoke_pending_merge_if_withdrawn(host, owner, repo, pr, state).await;
        merge_judge::retry_pending_escalation(host, owner, repo, pr, None, state).await;
        merge_judge::retry_pending_cancel(host, owner, repo, pr, state).await;
    }
}

/// Inverse of [`sweep_judge_key`]: `(host, owner, repo, pr_number)`.
fn parse_sweep_judge_key(key: &str) -> Option<(&str, &str, &str, &str)> {
    let (rest, pr) = key.rsplit_once('#')?;
    let mut parts = rest.splitn(3, '/');
    let host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    if host.is_empty() || owner.is_empty() || repo.is_empty() || pr.is_empty() {
        return None;
    }
    Some((host, owner, repo, pr))
}

/// Key for per-PR sweeper judge state. Includes the host because one Lab can
/// watch the same `owner/repo` on several GitHub hosts.
fn sweep_judge_key(host: &str, full_repo: &str, pr_number: u64) -> String {
    format!("{host}/{full_repo}#{pr_number}")
}

/// No verdict covers this PR's current state this sweep (not ready, readiness
/// unknown, or the head moved). In enforce mode, cancel any GitHub merge
/// where a policy (may) apply or the PR changes a policy file; repos without
/// a policy keep their auto-merge. Loads the repo policy into the per-sweep
/// cache; a failed lookup counts as "applies". Observe mode does nothing.
async fn sweep_cancel_unready_merge(
    config: &LabConfig,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    repo_policy: &mut Option<Result<Option<merge_judge::MergePolicy>, String>>,
    state: &mut JudgeState,
) {
    let observe = config.merge.policy_mode == PolicyMode::Observe;
    if observe {
        return;
    }
    if repo_policy.is_none() {
        *repo_policy = Some(
            merge_judge::load_merge_policy(host, owner, repo)
                .await
                .map_err(|e| format!("{e:#}")),
        );
    }
    let policy_applies = match repo_policy {
        Some(Ok(p)) => Some(p.is_some()),
        _ => Some(true),
    };
    merge_judge::cancel_unapproved_merge(
        host,
        owner,
        repo,
        pr_number,
        observe,
        policy_applies,
        state,
    )
    .await;
}

/// A policy (may) apply but the judge can't run this sweep. A GitHub queue
/// entry or auto-merge left from before (e.g. a restart) isn't backed by a
/// current approval, so cancel it in enforce mode. `evaluate` does the same
/// once it runs; this covers the paths that return before it. Best effort.
async fn sweep_cancel_unjudged_merge(
    config: &LabConfig,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    state: &mut JudgeState,
) {
    if config.merge.policy_mode == PolicyMode::Observe {
        return;
    }
    // No verdict covers the PR now: an earlier approval must not survive
    // (it would make `retry_pending_cancel` skip the retry).
    if state.has_pending_merge() {
        state.clear_pending_merge();
        state.invalidate_verdict();
    }
    let result = merge_judge::cancel_github_merge(host, owner, repo, pr_number).await;
    if let Err(e) = &result {
        log::warn!(
            "⚠️  Auto-merge sweep: could not cancel GitHub merge for PR #{} in {}/{}: {:#}",
            pr_number,
            owner,
            repo,
            e
        );
    }
    // A failure is retried on later sweeps, even if the PR leaves the listing.
    state.note_cancel_result(result.is_ok());
}

/// Decide whether the sweeper may queue a merge for a deterministically
/// ready orphaned PR, honoring the repo's merge policy.
///
/// - No policy file and the PR doesn't change one: merge (unchanged behavior).
/// - Otherwise: run the merge judge. Only a Merge verdict in enforce mode
///   allows the merge; Escalate applies `gru:needs-human-review`; observe
///   mode posts the verdict and never merges.
///
/// Returns the merge to perform (pinned to the checked head; direct when a
/// policy applies), or `None` to skip the PR. Any lookup failure returns
/// `None`: the sweeper never merges a PR whose policy it could not check.
#[allow(clippy::too_many_arguments)]
async fn sweep_policy_allows_merge(
    config: &LabConfig,
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    listed_head_sha: &str,
    listed_base_ref: &str,
    repo_policy: &mut Option<Result<Option<merge_judge::MergePolicy>, String>>,
    minion_id: Option<&str>,
    judge_state: &mut JudgeState,
) -> Option<merge_judge::PendingMerge> {
    if listed_head_sha.is_empty() {
        log::warn!(
            "⚠️  Auto-merge sweep: no head SHA for PR #{} in {}/{}; skipping",
            pr_number,
            owner,
            repo
        );
        return None;
    }
    // The policy depends only on the repo's default branch: load it once
    // per repo per sweep. A failed lookup is cached too (as an error), so
    // every PR in the repo is skipped this sweep, except that PRs changing
    // a policy file are still escalated below.
    if repo_policy.is_none() {
        *repo_policy = Some(
            merge_judge::load_merge_policy(host, owner, repo)
                .await
                .map_err(|e| format!("{e:#}")),
        );
    }
    let changed_files = match merge_judge::fetch_pr_changed_files(host, owner, repo, pr_number)
        .await
    {
        Ok(files) => files,
        Err(e) => {
            log::warn!(
                "⚠️  Auto-merge sweep: could not list changed files for PR #{} in {}/{}: {:#}",
                pr_number,
                owner,
                repo,
                e
            );
            // Without the file list a policy-file change can't be ruled
            // out, so no merge (old or new) may stand.
            sweep_cancel_unjudged_merge(config, host, owner, repo, pr_number, judge_state).await;
            return None;
        }
    };
    // A PR that changes the policy file always escalates and needs no LLM,
    // so handle it here: a missing backend or temp dir, or an unreadable
    // policy on the default branch, must not leave it silently unmerged
    // with no label.
    if let Some(path) = merge_judge::find_policy_file_change(&changed_files) {
        merge_judge::handle_policy_file_change(
            host,
            owner,
            repo,
            pr_number,
            listed_head_sha,
            listed_base_ref,
            path,
            config.merge.policy_mode == PolicyMode::Observe,
            minion_id,
            judge_state,
        )
        .await;
        // Already escalated at this head: a human merges it by hand, so
        // leave any merge they requested alone. A failed escalation cancel
        // is retried via the pending escalation.
        return None;
    }

    // The protected-file check above doesn't depend on the default-branch
    // policy, so it runs even when that policy can't be read (e.g. a PR
    // fixing an oversized or symlinked policy file).
    let policy = match repo_policy.as_ref().expect("loaded above") {
        Ok(p) => p.clone(),
        Err(e) => {
            log::warn!(
                "⚠️  Auto-merge sweep: could not check merge policy for PR #{} in {}/{}: {}",
                pr_number,
                owner,
                repo,
                e
            );
            // Unconditionally: an earlier "no policy" result may be stale
            // (a policy added since), and this lookup can't confirm it.
            // Observe mode is a no-op inside.
            sweep_cancel_unjudged_merge(config, host, owner, repo, pr_number, judge_state).await;
            return None;
        }
    };
    if !sweep_needs_judge(policy.as_ref(), &changed_files) {
        match merge_judge::check_pending_reviews(host, owner, repo, pr_number, minion_id).await {
            Ok(merge_judge::ReviewCheck::Proceed { .. }) => {}
            Ok(merge_judge::ReviewCheck::Hold) => return None,
            Err(e) => {
                log::warn!(
                    "⚠️  Auto-merge sweep: could not check pending reviews for PR #{} in {}/{}: {:#}",
                    pr_number,
                    owner,
                    repo,
                    e
                );
                return None;
            }
        }
        return Some(merge_judge::PendingMerge {
            head_sha: listed_head_sha.to_string(),
            base_ref: listed_base_ref.to_string(),
            direct: false,
        });
    }

    // `config` is already validated, so `review_agent` names a known agent.
    // The review agent (`review_agent`, repo then global), else the repo's own
    // agent (`[repos."<spec>"] agent`), else the default.
    let backend = match crate::agent_registry::resolve_backend_with_config(
        config
            .review_agent_for_repo(host, owner, repo)
            .unwrap_or_else(|| config.default_agent_for_repo(host, owner, repo)),
        Some(config),
    ) {
        Ok(b) => b,
        Err(e) => {
            log::warn!(
                "⚠️  Auto-merge sweep: cannot run merge judge for PR #{} in {}/{}: {:#}",
                pr_number,
                owner,
                repo,
                e
            );
            sweep_cancel_unjudged_merge(config, host, owner, repo, pr_number, judge_state).await;
            return None;
        }
    };
    // A quota-paused backend can't produce a verdict, and invoking it would
    // count failures toward escalation. Wait for the reset, keeping any
    // unjudged GitHub merge cancelled.
    if let Some(pause) = crate::agent_quota::backend_paused_until(&*backend) {
        log::info!(
            "⏸️  Auto-merge sweep: agent {} quota paused until {}; deferring merge judge for PR #{} in {}/{}",
            pause.scope(),
            crate::agent_quota::format_until(pause.until),
            pr_number,
            owner,
            repo
        );
        sweep_cancel_unjudged_merge(config, host, owner, repo, pr_number, judge_state).await;
        return None;
    }
    let workdir = match judge_workdir().await {
        Ok(d) => d,
        Err(e) => {
            log::warn!("⚠️  Auto-merge sweep: {:#}", e);
            sweep_cancel_unjudged_merge(config, host, owner, repo, pr_number, judge_state).await;
            return None;
        }
    };

    let observe = config.merge.policy_mode == PolicyMode::Observe;
    match merge_judge::evaluate(
        backend.as_ref(),
        host,
        owner,
        repo,
        pr_number,
        workdir.path(),
        judge_state,
        config.merge.confidence_threshold.clamp(1, 10),
        // Reuse what was fetched above instead of fetching it again.
        merge_judge::PolicyInputs {
            changed_files: Some((listed_head_sha.to_string(), changed_files)),
            policy: Some(policy),
            observe,
        },
        minion_id,
    )
    .await
    {
        Ok(response) => match classify_sweep_verdict(response.as_ref(), observe) {
            SweepVerdict::Merge => {
                // The readiness checks ran against the head and base listed
                // at the start of this sweep. Only merge if the judge
                // evaluated that same head and base; otherwise what would be
                // merged never passed readiness or the policy check.
                if judge_state.last_head_sha() == Some(listed_head_sha)
                    && judge_state.last_base_ref() == Some(listed_base_ref)
                {
                    Some(merge_judge::PendingMerge {
                        head_sha: listed_head_sha.to_string(),
                        base_ref: listed_base_ref.to_string(),
                        // A pending auto-merge would also take later pushes.
                        direct: response.as_ref().is_some_and(|r| r.policy_applied),
                    })
                } else {
                    log::info!(
                        "Auto-merge sweep: PR #{} in {}/{} changed head or base during the sweep; re-checking next sweep",
                        pr_number,
                        owner,
                        repo
                    );
                    // Forget the verdict so the next sweep judges again
                    // after re-running readiness on the new head. Only the
                    // verdict: pending cancel/escalation work must survive.
                    judge_state.invalidate_verdict();
                    judge_state.clear_pending_merge();
                    None
                }
            }
            SweepVerdict::Skip => {
                if response.is_none() {
                    // Deliver an observe verdict whose earlier post failed.
                    merge_judge::retry_pending_observe(
                        host,
                        owner,
                        repo,
                        pr_number,
                        judge_state,
                        minion_id,
                    )
                    .await;
                    // A failed cancel is retried even while the judge is
                    // skipped (e.g. its Wait timer hasn't expired).
                    merge_judge::retry_pending_cancel(host, owner, repo, pr_number, judge_state)
                        .await;
                    // The judge only runs here when a policy applies. With
                    // no approval pending (e.g. a Wait verdict), a GitHub
                    // merge someone enabled since isn't backed by a Merge
                    // verdict: cancel it (observe mode: no action).
                    if !judge_state.has_pending_merge() {
                        merge_judge::cancel_unapproved_merge(
                            host,
                            owner,
                            repo,
                            pr_number,
                            observe,
                            Some(true),
                            judge_state,
                        )
                        .await;
                    }
                    // Retry an approved merge GitHub didn't accept yet, as
                    // long as the head is still the one the judge approved.
                    if let Some(pending) = judge_state.due_pending_merge() {
                        if pending.head_sha == listed_head_sha
                            && pending.base_ref == listed_base_ref
                        {
                            return Some(pending.clone());
                        }
                    }
                }
                None
            }
            SweepVerdict::Observe => {
                if let Some(response) = &response {
                    merge_judge::post_observe_verdict(
                        host,
                        owner,
                        repo,
                        pr_number,
                        judge_state,
                        response,
                        minion_id,
                    )
                    .await;
                }
                None
            }
            SweepVerdict::Escalate => {
                tprintln!(
                    "🚨 Auto-merge sweep: merge judge escalated PR #{} in {}/{} for human review",
                    pr_number,
                    owner,
                    repo,
                );
                if let Some(response) = &response {
                    merge_judge::escalate_pr(
                        host,
                        owner,
                        repo,
                        pr_number,
                        response,
                        minion_id,
                        judge_state,
                    )
                    .await;
                }
                None
            }
        },
        Err(e) => {
            log::warn!(
                "⚠️  Auto-merge sweep: merge judge failed for PR #{} in {}/{}: {:#}",
                pr_number,
                owner,
                repo,
                e
            );
            if judge_state.should_escalate_on_failure() && observe && judge_state.policy_may_apply()
            {
                // Observe mode never labels: report the failure instead.
                let response = JudgeResponse {
                    confidence: 0,
                    action: JudgeAction::Escalate,
                    reasoning: format!(
                        "The merge judge failed {} consecutive times (last error: {e:#}). \
                         In enforce mode this PR would be escalated for human review.",
                        judge_state.consecutive_failures()
                    ),
                    policy_rule: None,
                    policy_applied: true,
                };
                merge_judge::post_observe_verdict(
                    host,
                    owner,
                    repo,
                    pr_number,
                    judge_state,
                    &response,
                    minion_id,
                )
                .await;
                judge_state.mark_failure_escalated();
            } else if judge_state.should_escalate_on_failure() {
                let response = JudgeResponse {
                    confidence: 0,
                    action: JudgeAction::Escalate,
                    reasoning: format!(
                        "Merge judge failed {} consecutive times (last error: {}). \
                         Unable to evaluate merge readiness automatically.",
                        judge_state.consecutive_failures(),
                        e
                    ),
                    policy_rule: None,
                    policy_applied: judge_state.policy_may_apply(),
                };
                merge_judge::escalate_pr(
                    host,
                    owner,
                    repo,
                    pr_number,
                    &response,
                    minion_id,
                    judge_state,
                )
                .await;
                // Failed steps stay pending in escalate_pr and are retried
                // (head-checked); don't escalate this failure cap again.
                judge_state.mark_failure_escalated();
            }
            None
        }
    }
}

/// True when an orphaned PR must go through the merge judge: the repo has a
/// merge policy, or the PR changes a policy file (which always escalates).
///
/// Defensive: `sweep_policy_allows_merge` escalates policy-file changes
/// before calling this, so there the second half never matches. It's kept
/// so the predicate stays correct for any caller that doesn't.
fn sweep_needs_judge(policy: Option<&merge_judge::MergePolicy>, changed_files: &[String]) -> bool {
    policy.is_some() || merge_judge::find_policy_file_change(changed_files).is_some()
}

/// What the sweeper does with a judge result.
#[derive(Debug, PartialEq, Eq)]
enum SweepVerdict {
    /// Queue the merge.
    Merge,
    /// Leave the PR alone this sweep (wait verdict, or judge skipped).
    Skip,
    /// Apply `gru:needs-human-review` and post the verdict.
    Escalate,
    /// Observe mode: post the hypothetical verdict, take no action.
    Observe,
}

fn classify_sweep_verdict(response: Option<&JudgeResponse>, observe: bool) -> SweepVerdict {
    let Some(response) = response else {
        // Judge skipped (PR unchanged since its last verdict). A previous
        // Merge verdict either queued the merge or cleared this state, so
        // there is nothing to do.
        return SweepVerdict::Skip;
    };
    if observe && response.policy_applied {
        return SweepVerdict::Observe;
    }
    match response.action {
        JudgeAction::Merge => SweepVerdict::Merge,
        JudgeAction::Wait(_) => SweepVerdict::Skip,
        JudgeAction::Escalate => SweepVerdict::Escalate,
    }
}

/// Scratch working directory for a judge run outside any Minion worktree.
/// The judge prompt carries all PR context, so the directory only needs to
/// exist; it is a git repo because some backends refuse to run elsewhere.
async fn judge_workdir() -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix("gru-merge-judge-")
        .tempdir()
        .context("Failed to create merge judge working directory")?;
    match tokio::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .output()
        .await
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => log::warn!(
            "git init in merge judge workdir exited with {} (backends that need a repo will \
             fail): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => log::warn!(
            "git init in merge judge workdir failed (backends that need a repo will fail): {e}"
        ),
    }
    Ok(dir)
}

/// Returns `true` if the Minion has an unfinished quota-interrupted response or
/// CI fix.
/// `MinionInfo.worktree` is the Minion directory, where the marker lives. A
/// lookup error counts as pending, so a PR isn't released on a failed check.
fn has_pending_quota_response(info: &MinionInfo) -> bool {
    info.worktree
        .join(crate::commands::fix::monitor::QUOTA_PENDING_MARKER)
        .try_exists()
        .unwrap_or(true)
        || crate::ci::is_follow_up_pending(&info.worktree)
}

/// Predicate: returns `true` if a non-archived entry in `minions` matches the
/// given repo and PR number and is still responsible for the PR.
///
/// An entry is responsible when its process is alive (`is_running()`), or when
/// it is `Failed` (its push was refused, so the PR needs a human and the sweep
/// must not merge it). It is also responsible while it still has work to do:
/// an active phase (interrupted or waiting for a Lab slot to be resumed), a
/// recorded quota pause, an open question on the PR, or an unfinished
/// quota-interrupted response. Those
/// Minions may have fixes that aren't pushed yet.
///
/// So is an entry whose PR had CI jobs that GitHub refused to start: a new head may
/// have no checks yet and look ready. `reconcile_refused_ci` ends that.
///
/// Only PR-monitoring entries (`do`, `fix`, `adopt`) count when stopped: a
/// failed one-shot `review` entry linked to the PR must not block the sweep.
///
/// A held per-Minion advisory lock also counts: a manually resumed `Completed`
/// Minion may have no PID recorded while it handles feedback. Entries that have
/// not reached a terminal phase (including `Setup`, where `gru adopt` registers
/// a PR before its worker starts) are owned too.
///
/// A stopped entry that finished (`Completed`) has given up monitoring without
/// a label change (review-round cap, failed rebase, monitor timeout, repeated
/// API errors) and no longer owns the PR, so the sweep may merge it once it is
/// ready. A Minion being woken has a brief window before it records its PID;
/// the sweep can act on the PR in that window.
fn minion_has_pr_entry(minions: &[(String, MinionInfo)], full_repo: &str, pr_number: &str) -> bool {
    minion_has_pr_entry_with(minions, full_repo, pr_number, crate::minion_lock::is_held)
}

fn minion_has_pr_entry_with(
    minions: &[(String, MinionInfo)],
    full_repo: &str,
    pr_number: &str,
    lock_held: impl Fn(&str) -> bool,
) -> bool {
    minions.iter().any(|(id, info)| {
        info.repo == full_repo
            && info.pr.as_deref() == Some(pr_number)
            && info.archived_at.is_none()
            && (info.is_running()
                || (crate::minion_registry::is_pr_monitoring_command(&info.command)
                    && (info.orchestration_phase == OrchestrationPhase::Failed
                        || !info.orchestration_phase.is_terminal()
                        || info.quota_paused_until.is_some()
                        || info.pr_question.is_some()
                        || info.ci_refusal.is_some()
                        || has_pending_quota_response(info)))
                || lock_held(id))
    })
}

/// Returns `true` if a non-archived Minion in the registry still owns the given
/// PR (see [`minion_has_pr_entry_with`]: running, locked, `Failed`, unfinished,
/// quota-paused, waiting for an answer on the PR or for refused CI jobs, or with a pending quota response). Fails-safe to `true` on registry errors to avoid
/// double-queuing a merge.
async fn is_pr_monitored_by_live_minion(
    full_repo: &str,
    pr_number: u64,
    base_branch: &str,
    head_oid: &str,
) -> bool {
    let pr_str = pr_number.to_string();
    let repo = full_repo.to_string();
    let lookup = with_registry(move |registry| {
        let minions = registry.list();
        if minion_has_pr_entry(&minions, &repo, &pr_str) {
            return Ok((true, Vec::new()));
        }
        // Stopped monitoring Minions that look finished: entries recorded
        // `Completed` before rebase failures were held can still have unpushed
        // work in their checkout.
        let finished: Vec<(std::path::PathBuf, String)> = minions
            .iter()
            .filter(|(_, info)| {
                info.repo == repo
                    && info.pr.as_deref() == Some(pr_str.as_str())
                    && info.archived_at.is_none()
                    && crate::minion_registry::is_pr_monitoring_command(&info.command)
            })
            .map(|(_, info)| (info.worktree.clone(), info.branch.clone()))
            .collect();
        Ok((false, finished))
    })
    .await;
    match lookup {
        Ok((true, _)) => true,
        Ok((false, finished)) => {
            for (worktree, branch) in finished {
                if finished_checkout_has_unpushed_work(&worktree, &branch, base_branch, head_oid)
                    .await
                {
                    log::warn!(
                        "PR #{pr_number} in {full_repo}: a stopped Minion's checkout has unpushed or uncommitted work, so the sweep is holding the PR. Resolve or remove it, or see docs/LAB.md on holding and releasing PRs"
                    );
                    return true;
                }
            }
            false
        }
        Err(e) => {
            log::warn!(
                "Failed to check registry for PR #{}: {} — assuming monitored (fail-safe)",
                pr_number,
                e
            );
            true
        }
    }
}

/// Best-effort check of a finished Minion's checkout for work the PR lacks:
/// edits, or commits that aren't published. A missing checkout, or a missing
/// ref to compare against, counts as nothing pending, since a finished
/// Minion's checkout is often cleaned up and holding the PR forever would
/// defeat the sweep. A checkout that exists but can't be inspected counts as
/// pending.
async fn finished_checkout_has_unpushed_work(
    minion_dir: &std::path::Path,
    branch: &str,
    base_branch: &str,
    head_oid: &str,
) -> bool {
    use crate::git::git_output;
    // Find the checkout. Markers are read with `symlink_metadata` so a
    // dangling `.git` still counts. A lookup error is not a missing checkout:
    // hold the PR. So is a `checkout/` directory with contents but no marker.
    let marker = |dir: &std::path::Path| match dir.join(".git").symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let checkout = {
        // The legacy layout (the Minion directory is the checkout) can also
        // have tracked files under `checkout/`, so check its marker first.
        match marker(minion_dir) {
            Err(_) => return true,
            Ok(true) => minion_dir.to_path_buf(),
            Ok(false) => {
                let sub = minion_dir.join("checkout");
                match marker(&sub) {
                    Err(_) => return true,
                    Ok(true) => sub,
                    Ok(false) => match std::fs::read_dir(&sub) {
                        Ok(mut entries) => {
                            if entries.next().is_some() {
                                return true;
                            }
                            return false;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
                        Err(_) => return true,
                    },
                }
            }
        }
    };
    match git_output(
        &checkout,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .await
    {
        Ok(out) if out.status.success() => {
            if crate::git::status_has_pending_changes(
                &out.stdout,
                crate::git::is_legacy_checkout(&checkout),
            ) {
                return true;
            }
        }
        _ => return true,
    }
    // `Ok(None)` is a genuinely missing ref; `Err` is an inspection failure.
    let rev = |refname: String| {
        let checkout = checkout.clone();
        async move {
            let spec = format!("{refname}^{{commit}}");
            let out = git_output(&checkout, &["rev-parse", "--verify", "--quiet", &spec])
                .await
                .map_err(|_| ())?;
            match out.status.code() {
                Some(0) => Ok(Some(
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                )),
                Some(1) => Ok(None),
                _ => Err(()),
            }
        }
    };
    let is_ancestor = |a: String, b: String| {
        let checkout = checkout.clone();
        async move {
            let out = git_output(&checkout, &["merge-base", "--is-ancestor", &a, &b])
                .await
                .map_err(|_| ())?;
            match out.status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(()),
            }
        }
    };
    let Ok(remote) = rev(format!("refs/remotes/origin/{branch}")).await else {
        return true;
    };
    let Ok(synced) = rev(crate::git::synced_ref(branch)).await else {
        return true;
    };
    let Ok(local) = rev(format!("refs/heads/{branch}")).await else {
        return true;
    };
    // The listed PR head, if it's a commit we have, counts as published.
    let listed = match rev(head_oid.to_string()).await {
        Ok(v) => v,
        Err(()) => return true,
    };
    if let Some(local) = &local {
        // Published: equal to the remote tip, Gru's checkpoint, or the listed
        // PR head (any of them may have been force-pushed or rewritten since).
        let published = remote.as_deref() == Some(local.as_str())
            || synced.as_deref() == Some(local.as_str())
            || listed.as_deref() == Some(local.as_str());
        if !published {
            // Prefer the listed PR head over the cached tracking ref, which
            // the sweep never refreshes.
            match listed.as_ref().or(remote.as_ref()) {
                Some(target) => match is_ancestor(local.clone(), target.clone()).await {
                    Ok(false) | Err(()) => return true,
                    Ok(true) => {}
                },
                // Nothing to verify the branch's commits against.
                None => return true,
            }
            // Rewound behind what Gru last integrated or pushed.
            if let Some(synced) = &synced {
                match is_ancestor(local.clone(), synced.clone()).await {
                    Ok(true) | Err(()) => return true,
                    Ok(false) => {}
                }
            }
        }
    }
    // A HEAD that is detached or on another branch with commits that aren't
    // on the PR branch, its checkpoint, the listed PR head, or the PR's base (e.g. an agent's
    // unpublished rebase). Commits only some unrelated remote branch has
    // still count. Checkouts of published commits don't.
    let mut known: Vec<String> = Vec::new();
    known.extend(remote);
    known.extend(synced);
    known.extend(listed);
    match rev(format!("refs/remotes/origin/{base_branch}")).await {
        Ok(tip) => known.extend(tip),
        Err(()) => return true,
    }
    if !known.is_empty() {
        let mut args: Vec<&str> = vec!["rev-list", "-n", "1", "HEAD", "--not"];
        args.extend(known.iter().map(String::as_str));
        match git_output(&checkout, &args).await {
            Ok(out) if out.status.success() => {
                if !out.stdout.is_empty() {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// Returns `true` if a non-archived Minion attached to the PR has a live
/// process. Fails safe to `true` on registry errors, so nothing is cancelled
/// under a Minion that may be running.
async fn is_pr_minion_running(full_repo: &str, pr_number: u64) -> bool {
    let pr_str = pr_number.to_string();
    let repo = full_repo.to_string();
    match with_registry(move |registry| {
        Ok(registry.list().iter().any(|(_id, info)| {
            info.repo == repo
                && info.pr.as_deref() == Some(pr_str.as_str())
                && info.archived_at.is_none()
                && info.is_running()
        }))
    })
    .await
    {
        Ok(result) => result,
        Err(e) => {
            log::warn!("Failed to check registry for PR #{pr_number}: {e} — assuming running");
            true
        }
    }
}

/// Whether process shutdown has been requested (see [`crate::shutdown`]).
fn shutting_down() -> bool {
    crate::shutdown::global().is_triggered()
}

/// What `gru lab` does with a SIGINT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptAction {
    /// First signal: start a graceful shutdown.
    StartGracefulShutdown,
    /// Shutdown is already underway (from an earlier Ctrl-C or SIGTERM): exit now.
    ForceExit,
}

/// Decide how to handle a SIGINT, latching `shutdown_flag`.
fn classify_interrupt(shutdown_flag: &AtomicBool) -> InterruptAction {
    if shutdown_flag.swap(true, Ordering::AcqRel) {
        InterruptAction::ForceExit
    } else {
        InterruptAction::StartGracefulShutdown
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_parse_sweep_judge_key_roundtrip() {
        let key = sweep_judge_key("github.com", "acme/widgets", 42);
        assert_eq!(
            parse_sweep_judge_key(&key),
            Some(("github.com", "acme", "widgets", "42"))
        );
        assert_eq!(parse_sweep_judge_key("nohash"), None);
        assert_eq!(parse_sweep_judge_key("host/owner#1"), None);
    }

    use super::*;
    use crate::minion_registry::is_process_alive;

    #[test]
    fn test_classify_interrupt_first_then_second() {
        let flag = AtomicBool::new(false);
        assert_eq!(
            classify_interrupt(&flag),
            InterruptAction::StartGracefulShutdown
        );
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(classify_interrupt(&flag), InterruptAction::ForceExit);
        assert_eq!(classify_interrupt(&flag), InterruptAction::ForceExit);
    }

    #[test]
    fn test_classify_interrupt_after_sigterm_force_exits() {
        // The SIGTERM handler sets the flag; the next Ctrl-C must force-exit.
        let flag = AtomicBool::new(false);
        flag.store(true, Ordering::Release);
        assert_eq!(classify_interrupt(&flag), InterruptAction::ForceExit);
    }

    // --- auto-merge sweeper merge-policy gating (#951) ---

    fn judge_response(action: JudgeAction, policy_applied: bool) -> JudgeResponse {
        JudgeResponse {
            confidence: 9,
            action,
            reasoning: "r".to_string(),
            policy_rule: None,
            policy_applied,
        }
    }

    #[test]
    fn test_sweep_needs_judge_without_policy_or_policy_change() {
        let files = vec!["src/main.rs".to_string(), "README.md".to_string()];
        assert!(!sweep_needs_judge(None, &files));
    }

    #[test]
    fn test_sweep_needs_judge_when_policy_exists() {
        let policy = merge_judge::MergePolicy {
            path: "MERGE_POLICY.md",
            content: "Auth changes need a human.".to_string(),
        };
        assert!(sweep_needs_judge(
            Some(&policy),
            &["src/auth.rs".to_string()]
        ));
    }

    #[test]
    fn test_sweep_needs_judge_when_pr_changes_policy_file() {
        let files = vec!["docs/MERGE_POLICY.md".to_string()];
        assert!(sweep_needs_judge(None, &files));
    }

    #[test]
    fn test_classify_sweep_verdict_enforce() {
        let merge = judge_response(JudgeAction::Merge, true);
        let escalate = judge_response(JudgeAction::Escalate, true);
        let wait = judge_response(JudgeAction::Wait(Duration::from_secs(60)), true);
        assert_eq!(
            classify_sweep_verdict(Some(&merge), false),
            SweepVerdict::Merge
        );
        assert_eq!(
            classify_sweep_verdict(Some(&escalate), false),
            SweepVerdict::Escalate
        );
        assert_eq!(
            classify_sweep_verdict(Some(&wait), false),
            SweepVerdict::Skip
        );
        assert_eq!(classify_sweep_verdict(None, false), SweepVerdict::Skip);
    }

    #[test]
    fn test_classify_sweep_verdict_policy_change_never_merges() {
        let response = merge_judge::policy_change_escalation("MERGE_POLICY.md");
        assert_eq!(
            classify_sweep_verdict(Some(&response), false),
            SweepVerdict::Escalate
        );
    }

    #[test]
    fn test_classify_sweep_verdict_observe_never_acts() {
        for action in [JudgeAction::Merge, JudgeAction::Escalate] {
            let response = judge_response(action, true);
            assert_eq!(
                classify_sweep_verdict(Some(&response), true),
                SweepVerdict::Observe
            );
        }
    }

    #[test]
    fn test_classify_sweep_verdict_observe_ignored_without_policy() {
        let response = judge_response(JudgeAction::Merge, false);
        assert_eq!(
            classify_sweep_verdict(Some(&response), true),
            SweepVerdict::Merge
        );
    }

    #[test]
    fn test_sweep_judge_key() {
        assert_eq!(
            sweep_judge_key("github.com", "o/r", 12),
            "github.com/o/r#12"
        );
        assert_ne!(
            sweep_judge_key("github.com", "o/r", 12),
            sweep_judge_key("ghe.corp.com", "o/r", 12)
        );
    }

    #[tokio::test]
    async fn test_reap_children_empty() {
        let mut children: Vec<SpawnedChild> = Vec::new();
        let mut retry_queue = RetryQueue::new(3, 300);
        reap_children(
            &LabConfig::default(),
            &mut children,
            &mut retry_queue,
            &mut HashSet::new(),
        )
        .await;
        assert!(children.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_blocked_worker_exit_does_not_restore_ready_or_retry() {
        use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

        // Set PATH only in a subprocess so concurrent tests cannot use the fake gh.
        const FIXTURE_LOG: &str = "GRU_BLOCKED_WORKER_TEST_GH_LOG";
        if std::env::var_os(FIXTURE_LOG).is_none() {
            let fixture = tempfile::tempdir().unwrap();
            let gh = fixture.path().join("gh");
            let log = fixture.path().join("gh.log");
            std::fs::write(
                &gh,
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$GRU_BLOCKED_WORKER_TEST_GH_LOG"
case "$1 $2" in
    "issue view") printf '%s\n' '{"labels":[{"name":"gru:blocked"},{"name":"gru:in-progress"}]}' ;;
    "issue edit") ;;
    *) exit 1 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();

            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env("PATH", fixture.path())
                .env(FIXTURE_LOG, &log)
                .args([
                    "--exact",
                    "commands::lab::tests::test_blocked_worker_exit_does_not_restore_ready_or_retry",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = std::fs::read_to_string(log).unwrap();
            let calls: Vec<_> = calls.lines().collect();
            assert_eq!(
                calls,
                [
                    "issue view 42 --repo fixture/gru --json labels",
                    "issue edit 42 --repo fixture/gru --remove-label gru:in-progress",
                ],
            );
            return;
        }

        let meta = SpawnMeta {
            host: "github.com".into(),
            owner: "fixture".into(),
            repo: "gru".into(),
            issue_number: 42,
            ready_label: labels::TODO.into(),
            spawned_at: Instant::now(),
            retry_attempt: 1,
            quota_target: builtin("claude"),
            quota_waits: 0,
        };
        let mut retries = RetryQueue::new(3, 300);
        assert!(retries.enqueue_failure(
            &meta.host,
            &meta.owner,
            &meta.repo,
            meta.issue_number,
            0,
            "prior failure",
            None,
            None,
            &meta.ready_label,
        ));
        handle_failed_exit(
            &meta,
            std::process::ExitStatus::from_raw(1 << 8),
            Duration::from_secs(60),
            &mut retries,
        )
        .await;
        assert!(!retries.has_pending(&meta.host, &meta.owner, &meta.repo, meta.issue_number));
    }

    #[tokio::test]
    async fn test_quota_exit_requeues_without_counting_attempt() {
        use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

        // Same subprocess pattern as the blocked-worker test: PATH (fake gh)
        // and HOME (empty registry, pause file) only change in a child.
        const FIXTURE_LOG: &str = "GRU_QUOTA_EXIT_TEST_GH_LOG";
        if std::env::var_os(FIXTURE_LOG).is_none() {
            let fixture = tempfile::tempdir().unwrap();
            let gh = fixture.path().join("gh");
            let log = fixture.path().join("gh.log");
            std::fs::write(
                &gh,
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$GRU_QUOTA_EXIT_TEST_GH_LOG"
case "$1 $2" in
    "issue edit") ;;
    *) exit 1 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();

            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env("PATH", fixture.path())
                .env("HOME", fixture.path())
                .env(FIXTURE_LOG, &log)
                .args([
                    "--exact",
                    "commands::lab::tests::test_quota_exit_requeues_without_counting_attempt",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let calls = std::fs::read_to_string(log).unwrap();
            let calls: Vec<_> = calls.lines().collect();
            // No label check and no gru:blocked: just restore the ready label.
            assert_eq!(
                calls,
                ["issue edit 42 --repo fixture/gru --add-label gru:todo --remove-label gru:in-progress"],
            );
            return;
        }

        let reset = Utc::now() + chrono::Duration::hours(2);
        crate::agent_quota::record_pause(
            &builtin("antigravity"),
            reset,
            "Individual quota reached",
        );

        let meta = SpawnMeta {
            host: "github.com".into(),
            owner: "fixture".into(),
            repo: "gru".into(),
            issue_number: 42,
            ready_label: labels::TODO.into(),
            spawned_at: Instant::now(),
            // Already at the last allowed attempt: a counted failure here
            // would trip the circuit breaker.
            retry_attempt: 1,
            quota_target: builtin("antigravity"),
            quota_waits: 0,
        };
        let mut retries = RetryQueue::new(1, 300);
        handle_failed_exit(
            &meta,
            std::process::ExitStatus::from_raw(EXIT_QUOTA_EXHAUSTED << 8),
            Duration::from_secs(20),
            &mut retries,
        )
        .await;

        let entries = retries.pending_entries();
        assert_eq!(entries.len(), 1);
        let entry = entries[0];
        assert_eq!(entry.kind, RetryKind::QuotaWait);
        assert_eq!(entry.attempt, 1, "quota exits don't use up retry attempts");
        assert_eq!(entry.quota_agent, Some(builtin("antigravity")));
        let wait = entry.due_at.saturating_duration_since(Instant::now());
        assert!(
            (Duration::from_secs(7100)..=Duration::from_secs(7200)).contains(&wait),
            "due at the quota reset, got {:?}",
            wait
        );
    }

    /// The quota target of a built-in agent with default settings.
    fn builtin(name: &str) -> QuotaTarget {
        quota_target(name, None)
    }

    fn quota_lab_config(fallback: Option<&str>) -> LabConfig {
        let mut config = per_repo_lab_config();
        config.agent.quota_fallback = fallback.map(String::from);
        config
    }

    #[test]
    fn test_choose_lab_agent_uses_primary_when_not_paused() {
        let config = quota_lab_config(Some("claude"));
        assert_eq!(
            choose_lab_agent_with(&config, "agy-high", |_| None, |_| true),
            LabAgentChoice::Use("agy-high")
        );
    }

    #[test]
    fn test_choose_lab_agent_pauses_profile_by_backend() {
        // `agy-high` runs on antigravity, so an antigravity pause covers it.
        let config = quota_lab_config(None);
        let until = Utc::now() + chrono::Duration::hours(1);
        assert_eq!(
            choose_lab_agent_with(
                &config,
                "agy-high",
                |t| (t.backend == "antigravity").then_some(until),
                |_| true
            ),
            LabAgentChoice::Paused {
                target: builtin("antigravity"),
                until
            }
        );
    }

    #[test]
    fn test_choose_lab_agent_switches_to_unpaused_fallback() {
        let config = quota_lab_config(Some("claude"));
        let until = Utc::now() + chrono::Duration::hours(1);
        assert_eq!(
            choose_lab_agent_with(
                &config,
                "agy-high",
                |t| (t.backend == "antigravity").then_some(until),
                |_| true
            ),
            LabAgentChoice::Use("claude")
        );
        // Fallback paused as well: wait.
        assert!(matches!(
            choose_lab_agent_with(&config, "agy-high", |_| Some(until), |_| true),
            LabAgentChoice::Paused { .. }
        ));
        // Fallback on the same backend as the paused agent: wait.
        let config = quota_lab_config(Some("antigravity"));
        assert!(matches!(
            choose_lab_agent_with(
                &config,
                "agy-high",
                |t| (t.backend == "antigravity").then_some(until),
                |_| true
            ),
            LabAgentChoice::Paused { .. }
        ));
        // Fallback not installed: wait rather than claim with it.
        let config = quota_lab_config(Some("claude"));
        assert!(matches!(
            choose_lab_agent_with(
                &config,
                "agy-high",
                |t| (t.backend == "antigravity").then_some(until),
                |_| false
            ),
            LabAgentChoice::Paused { .. }
        ));
    }

    #[test]
    fn test_choose_lab_agent_matches_pauses_by_model() {
        let mut config = quota_lab_config(None);
        for (name, model) in [("claude-opus", "opus"), ("claude-sonnet", "sonnet")] {
            config.agent.profiles.insert(
                name.to_string(),
                toml::from_str(&format!("backend = \"claude\"\nmodel = \"{model}\"")).unwrap(),
            );
        }
        let until = Utc::now() + chrono::Duration::hours(1);
        let opus = |t: &QuotaTarget| (t.model.as_deref() == Some("opus")).then_some(until);
        assert!(matches!(
            choose_lab_agent_with(&config, "claude-opus", opus, |_| true),
            LabAgentChoice::Paused { .. }
        ));
        assert_eq!(
            choose_lab_agent_with(&config, "claude-sonnet", opus, |_| true),
            LabAgentChoice::Use("claude-sonnet")
        );
        // A fallback on the same backend works when it uses another model.
        config.agent.quota_fallback = Some("claude-sonnet".to_string());
        assert_eq!(
            choose_lab_agent_with(&config, "claude-opus", opus, |_| true),
            LabAgentChoice::Use("claude-sonnet")
        );

        // Resuming a Minion checks the profile it was started with.
        let empty = RetryQueue::new(3, 300);
        let mut candidate = make_resumable("M001", "fotoetienne/gru", Some(42));
        candidate.info.agent_profile = Some("claude-opus".to_string());
        assert!(held_for_quota(&config, &candidate, &empty, opus));
        candidate.info.set_phase(OrchestrationPhase::Waiting);
        assert!(held_for_quota(&config, &candidate, &empty, opus));
        candidate.info.agent_profile = Some("claude-sonnet".to_string());
        assert!(!held_for_quota(&config, &candidate, &empty, opus));
    }

    #[test]
    fn test_quota_exit_waits_on_the_minions_recorded_agent() {
        let recorded = Utc::now() + chrono::Duration::hours(1);
        let shared = recorded + chrono::Duration::hours(5);
        let (agy, claude) = (builtin("antigravity"), builtin("claude"));
        let agy_paused = |t: &QuotaTarget| (*t == agy).then_some(shared);
        // An auto-resumed Minion keeps its own agent, whichever Lab passed.
        assert_eq!(
            quota_exit_wait(
                Some((recorded, vec![agy.clone(), claude.clone()])),
                &claude,
                agy_paused
            ),
            (agy.clone(), Some(shared))
        );
        assert_eq!(
            quota_exit_wait(Some((recorded, vec![claude.clone()])), &agy, agy_paused),
            (claude.clone(), Some(recorded))
        );
        // No recorded agent, or nothing recorded: the spawned one.
        assert_eq!(
            quota_exit_wait(Some((recorded, Vec::new())), &agy, agy_paused),
            (agy.clone(), Some(shared))
        );
        assert_eq!(
            quota_exit_wait(None, &claude, agy_paused),
            (claude.clone(), None)
        );
    }

    #[test]
    fn test_find_quota_paused_owner() {
        let worktree = tempfile::tempdir().unwrap();
        let mut paused = make_resumable("M001", "fotoetienne/gru", Some(42)).info;
        paused.worktree = worktree.path().to_path_buf();
        paused.quota_paused_until = Some(Utc::now() - chrono::Duration::minutes(5));
        let owner =
            |info: &MinionInfo| find_quota_paused_owner(&[("M001".to_string(), info.clone())]);

        assert_eq!(owner(&paused), Some("M001".to_string()));

        // No pause recorded, a terminal phase, or a missing worktree: not owned.
        let mut plain = paused.clone();
        plain.quota_paused_until = None;
        assert_eq!(owner(&plain), None);
        let mut failed = paused.clone();
        failed.orchestration_phase = OrchestrationPhase::Failed;
        assert_eq!(owner(&failed), None);
        let mut gone = paused.clone();
        gone.worktree = worktree.path().join("missing");
        assert_eq!(owner(&gone), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_recovery_relabels_waiting_issue() {
        let test = "commands::lab::tests::test_recovery_relabels_waiting_issue";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        // Replace the shared fake (HOME is its directory) with one that lists
        // a stuck issue #42.
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue list"*) echo '[{"number":42,"updatedAt":"2020-01-01T00:00:00Z"}]' ;;
esac
"#,
        )
        .unwrap();
        let mut info = make_resumable("M001", "o/r", Some(42)).info;
        info.worktree = home.join("work");
        std::fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
        info.mode = MinionMode::Stopped;
        info.pid = None;
        info.set_phase(OrchestrationPhase::Waiting);
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();

        let mut config = LabConfig::default();
        config.daemon.repos = vec!["o/r".to_string()];
        assert!(find_resumable_minions(&config).await.unwrap().is_empty());
        recover_stuck_in_progress_issues(&config, &mut RecoveryTracker::new())
            .await
            .unwrap();
        let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap();
        assert!(calls.contains("--add-label gru:waiting"), "{calls}");
        assert!(!calls.contains("--add-label gru:todo"), "{calls}");
        assert!(!calls.contains("issue comment"), "{calls}");
    }

    /// Issue #42 has the ready label because Gru's label changes failed, and an
    /// older Minion was interrupted before a newer one asked a question.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_starts_nothing_on_waiting_issue() {
        let test = "commands::lab::tests::test_lab_starts_nothing_on_waiting_issue";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue list"*) echo '[{"number":42,"title":"t","body":"","labels":[{"name":"gru:todo"}]}]' ;;
    "issue view"*) echo '{"title":"t","body":"","state":"OPEN","labels":[{"name":"gru:todo"}]}' ;;
esac
"#,
        )
        .unwrap();
        let minion = |id: &str, phase, age_mins| {
            let mut minion = make_resumable(id, "o/r", Some(42));
            let info = &mut minion.info;
            info.worktree = home.join(id);
            std::fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
            info.mode = MinionMode::Stopped;
            info.pid = None;
            info.set_phase(phase);
            info.last_activity = Utc::now() - chrono::Duration::minutes(age_mins);
            minion
        };
        let old = minion("M001", OrchestrationPhase::RunningAgent, 60);
        let waiting = minion("M002", OrchestrationPhase::Waiting, 1);
        for m in [&old, &waiting] {
            let (id, info) = (m.minion_id.clone(), m.info.clone());
            with_registry(move |reg| reg.register(id, info))
                .await
                .unwrap();
        }
        let calls = || std::fs::read_to_string(home.join("gh.calls")).unwrap_or_default();

        assert!(!should_resume_candidate(&old, "github.com", 3).await);
        assert_eq!(calls(), "", "decided from the registry alone");

        let mut config = LabConfig::default();
        config.daemon.repos = vec!["o/r".to_string()];
        config.daemon.min_free_disk_gb = 0;
        let mut children = Vec::new();
        let mut available = 2;
        let mut retries = RetryQueue::new(3, 0);
        let spawned = spawn_for_candidate_issues(
            &config,
            &mut children,
            &mut available,
            labels::TODO,
            &AtomicBool::new(false),
            &mut retries,
        )
        .await
        .unwrap();
        assert_eq!(spawned, 0);
        assert!(calls().contains("--add-label gru:waiting"), "{}", calls());

        std::fs::remove_file(home.join("gh.calls")).unwrap();
        assert!(retries.enqueue_failure(
            "github.com",
            "o",
            "r",
            42,
            0,
            "failed",
            None,
            None,
            labels::TODO
        ));
        let dispatched = dispatch_due_retries(&config, &mut retries, &mut children, &mut available)
            .await
            .unwrap();
        assert_eq!(dispatched, 0);
        assert!(retries.is_empty(), "the retry is dropped");
        assert!(children.is_empty());
        assert!(calls().contains("--add-label gru:waiting"), "{}", calls());
        assert!(!calls().contains("gru:in-progress"), "{}", calls());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_starts_nothing_while_disk_space_is_low() {
        let test = "commands::lab::tests::test_lab_starts_nothing_while_disk_space_is_low";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        // Issue 42 has a retry, 43 an interrupted Minion, and 44 is new.
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue list"*) echo '[{"number":44,"title":"t","body":"","labels":[{"name":"gru:todo"}]}]' ;;
    "issue view"*) echo '{"title":"t","body":"","state":"OPEN","labels":[{"name":"gru:todo"}]}' ;;
    *"--jq .state") echo open ;;
esac
"#,
        )
        .unwrap();
        let gru = home.join("gru");
        std::fs::write(&gru, "#!/bin/sh\nsleep 1\n").unwrap();
        std::fs::set_permissions(&gru, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::env::set_var("GRU_TEST_EXE", &gru);
        let mut info = make_resumable("M001", "o/r", Some(43)).info;
        info.worktree = home.join("work");
        std::fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
        info.mode = MinionMode::Stopped;
        info.pid = None;
        info.pr = None;
        info.set_phase(OrchestrationPhase::RunningAgent);
        info.attempt_count = 1;
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();

        let mut config = LabConfig::default();
        config.daemon.repos = vec!["o/r".to_string()];
        config.daemon.max_slots = 5;
        config.daemon.min_free_disk_gb = u64::MAX;
        let mut retries = RetryQueue::new(3, 0);
        assert!(retries.enqueue_failure(
            "github.com",
            "o",
            "r",
            42,
            1,
            "failed",
            None,
            None,
            labels::TODO
        ));
        let attempt = retries.pending_entries()[0].attempt;
        let (mut children, mut resumed) = (Vec::new(), HashSet::new());
        let (mut checks, mut refusal_checks) = (HashMap::new(), HashMap::new());
        let shutdown = AtomicBool::new(false);
        let mut paused = false;
        note_disk_space(&config, &mut paused);
        assert!(paused);

        // Also if space runs out in the middle of a poll.
        let (mut free, no_retries) = (5, RetryQueue::new(3, 0));
        let started = dispatch_due_retries(&config, &mut retries, &mut children, &mut free).await;
        assert_eq!(started.unwrap(), 0);
        let started = resume_interrupted_minions(
            &config,
            &mut children,
            &mut free,
            3,
            &mut resumed,
            &no_retries,
        );
        assert_eq!(started.await.unwrap(), 0);
        let started = spawn_for_candidate_issues(
            &config,
            &mut children,
            &mut free,
            labels::TODO,
            &shutdown,
            &mut retries,
        );
        assert_eq!(started.await.unwrap(), 0);
        let poll = poll_and_spawn(
            &config,
            &mut children,
            &mut retries,
            false,
            &mut resumed,
            &mut checks,
            &mut refusal_checks,
            &shutdown,
        );
        let poll = poll.await.unwrap();
        assert_eq!(poll.spawned, 0);
        assert!(poll.held_back, "keeps polling at the base interval");
        assert!(children.is_empty() && resumed.is_empty());
        let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap_or_default();
        assert!(!calls.contains("issue edit"), "nothing claimed: {calls}");
        let entries = retries.pending_entries();
        assert_eq!((entries.len(), entries[0].attempt), (1, attempt));
        let count = with_registry(|reg| Ok(reg.get("M001").unwrap().attempt_count));
        assert_eq!(count.await.unwrap(), 1);

        config.daemon.min_free_disk_gb = 0;
        note_disk_space(&config, &mut paused);
        assert!(!paused);
        let poll = poll_and_spawn(
            &config,
            &mut children,
            &mut retries,
            false,
            &mut resumed,
            &mut checks,
            &mut refusal_checks,
            &shutdown,
        );
        assert_eq!(
            poll.await.unwrap().spawned,
            3,
            "retry, resume and new issue"
        );
        for child in &mut children {
            child.child.wait().await.unwrap();
        }
    }

    /// The disk fills up while the Lab claims an issue.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_gives_back_claims_when_disk_space_runs_out() {
        let test = "commands::lab::tests::test_lab_gives_back_claims_when_disk_space_runs_out";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue list"*) echo '[{"number":44,"title":"t","body":"","labels":[{"name":"gru:todo"}]}]' ;;
    "issue view"*) echo '{"title":"t","body":"","state":"OPEN","labels":[{"name":"gru:todo"}]}' ;;
    *"--add-label gru:in-progress"*) echo 0 > "$HOME/free" ;;
    *"--jq .state") echo open ;;
esac
"#,
        )
        .unwrap();
        std::env::set_var("GRU_TEST_EXE", home.join("no-gru"));
        std::env::set_var("GRU_TEST_FREE_BYTES", home.join("free"));
        let calls = || std::fs::read_to_string(home.join("gh.calls")).unwrap_or_default();
        let reset = || {
            std::fs::write(home.join("free"), u64::MAX.to_string()).unwrap();
            let _ = std::fs::remove_file(home.join("gh.calls"));
        };
        let claimed_and_released = || {
            let calls = calls();
            let claim = calls.find("--add-label gru:in-progress");
            let release = calls.rfind("--add-label gru:todo");
            claim.is_some() && claim < release
        };
        // Its resume, or the retry of its issue, claims the issue again.
        let mut info = make_resumable("M001", "o/r", Some(43)).info;
        info.worktree = home.join("work");
        std::fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
        info.mode = MinionMode::Stopped;
        info.pid = None;
        info.pr = None;
        info.set_phase(OrchestrationPhase::RunningAgent);
        info.attempt_count = 1;
        info.quota_paused_until = Some(Utc::now() - chrono::Duration::hours(1));
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["o/r".to_string()];
        config.daemon.min_free_disk_gb = 1;
        let (mut children, mut free) = (Vec::new(), 5);
        let (mut retries, running) = (RetryQueue::new(3, 0), AtomicBool::new(false));

        reset();
        let started = spawn_for_candidate_issues(
            &config,
            &mut children,
            &mut free,
            labels::TODO,
            &running,
            &mut retries,
        );
        assert_eq!(started.await.unwrap(), 0);
        assert!(claimed_and_released(), "{}", calls());

        reset();
        let mut resumed = HashSet::new();
        let started = resume_interrupted_minions(
            &config,
            &mut children,
            &mut free,
            3,
            &mut resumed,
            &retries,
        );
        assert_eq!(started.await.unwrap(), 0);
        assert!(claimed_and_released(), "{}", calls());
        assert!(resumed.is_empty(), "may be resumed later");

        reset();
        let label = labels::TODO;
        assert!(retries.enqueue_failure("github.com", "o", "r", 43, 1, "x", None, None, label));
        let attempt = retries.pending_entries()[0].attempt;
        let started = dispatch_due_retries(&config, &mut retries, &mut children, &mut free).await;
        assert_eq!(started.unwrap(), 0);
        assert!(claimed_and_released(), "{}", calls());
        assert_eq!(retries.pending_entries()[0].attempt, attempt);
        assert!(children.is_empty() && free == 5);

        // A failed check starts nothing, and doesn't end a pause.
        std::fs::write(home.join("free"), "unknown").unwrap();
        assert!(low_disk(&config));
        for mut paused in [false, true] {
            note_disk_space(&config, &mut paused);
            assert!(paused);
        }
        reset();
        let mut paused = true;
        note_disk_space(&config, &mut paused);
        assert!(!paused && !low_disk(&config));
    }

    #[test]
    fn test_last_logged_error() {
        let log = "[ERROR gru] old\n🔄 Resuming\n[ERROR gru] Minion M001 is late.\nRun it again\n";
        assert_eq!(
            last_logged_error(log).as_deref(),
            Some("Minion M001 is late.\nRun it again")
        );
        assert_eq!(last_logged_error("[WARN  gru] hm\n"), None);
        assert_eq!(last_logged_error(""), None);
    }

    /// M001 asked question 1 on issue #42 of `o/r`. `gh` lists the lines of
    /// `$HOME/comments` as the issue's comments, and fails to comment if
    /// `$HOME/offline` exists. `gru` logs an error with its arguments and fails.
    #[cfg(unix)]
    async fn waiting_minion_fixture() -> (PathBuf, LabConfig) {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", home.display()));
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    *issues/42/comments*) cat "$HOME/comments" ;;
    *issues/42" --cache"*)
        [ -f "$HOME/fill" ] && echo 0 > "$HOME/free"
        cat "$HOME/state" ;;
    "issue comment"*) [ ! -f "$HOME/offline" ] ;;
    "issue view"*) echo '{"title":"t","body":"","state":"OPEN","labels":[]}' ;;
esac
"#,
        )
        .unwrap();
        std::fs::write(home.join("state"), "open").unwrap();
        let gru = home.join("gru");
        std::fs::write(
            &gru,
            "#!/bin/sh\nsleep 0.5\necho \"[ERROR gru] can't $*\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&gru, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::env::set_var("GRU_TEST_EXE", &gru);
        let mut info = make_resumable("M001", "o/r", Some(42)).info;
        info.worktree = home.join("work");
        std::fs::create_dir_all(info.worktree.join("checkout/.git")).unwrap();
        info.mode = MinionMode::Stopped;
        info.pid = None;
        info.set_phase(OrchestrationPhase::Waiting);
        info.answer_pending = true;
        info.last_question_number = 1;
        // Neither keeps an answered Minion from being resumed.
        info.attempt_count = 99;
        info.timeout_deadline = Some(Utc::now() - chrono::Duration::hours(1));
        with_registry(move |reg| reg.register("M001".to_string(), info))
            .await
            .unwrap();
        let mut config = LabConfig::default();
        config.daemon.repos = vec!["o/r".to_string()];
        config.daemon.min_free_disk_gb = 0;
        (home, config)
    }

    #[cfg(unix)]
    fn comment_line(id: u64, author: &str, association: &str, body: &str) -> String {
        let comment = serde_json::json!({
            "id": id, "body": body, "author": author,
            "author_type": "User", "association": association,
        });
        format!("{comment}\n")
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_resumes_answered_minion() {
        let test = "commands::lab::tests::test_lab_resumes_answered_minion";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        let question = comment_line(
            1,
            "me",
            "OWNER",
            "<!-- gru:question minion_id=M001 n=1 -->\nM001 asks\n\nA or B?",
        );
        let set_comments = |later: &str| {
            std::fs::write(home.join("comments"), format!("{question}{later}")).unwrap();
        };
        let calls = || std::fs::read_to_string(home.join("gh.calls")).unwrap_or_default();
        let reports = || calls().matches("gru:resume-failed").count();
        let retries = tokio::sync::Mutex::new(RetryQueue::new(3, 0));
        // How many resumes were attempted: each opens the resume log.
        let log = home.join(".gru/state/logs/resume-M001.log");
        let poll = |slots: usize| {
            let (config, retries, log) = (&config, &retries, &log);
            async move {
                let _ = std::fs::remove_file(log);
                let mut retries = retries.lock().await;
                let mut children = Vec::new();
                let mut available = slots;
                let resumed = resume_answered_minions(
                    config,
                    &mut children,
                    &mut available,
                    3,
                    &mut HashSet::new(),
                    &mut retries,
                )
                .await
                .unwrap();
                assert_eq!(slots - available, resumed, "a resume takes a slot");
                assert_eq!(children.len(), resumed);
                for child in &mut children {
                    let status = child.child.wait().await.unwrap();
                    let resumed = child.resumed_minion.as_ref().unwrap();
                    let answer = resumed.answer.as_ref().unwrap();
                    handle_answer_resume_exit(resumed, answer, status, &mut retries).await;
                }
                log.exists()
            }
        };

        set_comments("");
        assert!(!poll(1).await, "no reply yet");
        set_comments(&comment_line(2, "stranger", "NONE", "I'd say B"));
        assert!(!poll(1).await, "not a maintainer");

        let answer = comment_line(3, "me", "OWNER", "A");
        set_comments(&answer);
        assert!(!poll(0).await, "no free slot");
        let mut low = config.clone();
        low.daemon.min_free_disk_gb = u64::MAX;
        let resumed = resume_answered_minions(
            &low,
            &mut Vec::new(),
            &mut 1,
            3,
            &mut HashSet::new(),
            &mut *retries.lock().await,
        )
        .await;
        assert_eq!(resumed.unwrap(), 0, "not enough disk space");
        assert!(!log.exists());

        // The disk fills up while the Lab asks GitHub about the issue.
        std::env::set_var("GRU_TEST_FREE_BYTES", home.join("free"));
        std::fs::write(home.join("free"), u64::MAX.to_string()).unwrap();
        std::fs::write(home.join("fill"), "").unwrap();
        low.daemon.min_free_disk_gb = 1;
        let resumed = resume_answered_minions(
            &low,
            &mut Vec::new(),
            &mut 1,
            3,
            &mut HashSet::new(),
            &mut *retries.lock().await,
        )
        .await;
        assert_eq!(resumed.unwrap(), 0);
        assert_eq!(std::fs::read_to_string(home.join("free")).unwrap(), "0\n");
        assert!(!log.exists());
        assert_eq!(reports(), 0, "no failure to report");
        std::fs::remove_file(home.join("fill")).unwrap();

        // GitHub is unreachable for the report: tried again, but not right away.
        std::fs::write(home.join("offline"), "").unwrap();
        assert!(poll(1).await);
        assert_eq!(reports(), 1);
        std::fs::remove_file(home.join("offline")).unwrap();
        assert!(!poll(1).await);
        retries.lock().await.clear_report_hold("M001");
        assert!(poll(1).await);
        assert_eq!(reports(), 2);
        assert!(calls().contains("can't resume M001"), "{}", calls());
        assert!(calls().contains("--add-label gru:waiting"), "{}", calls());
        let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
            .await
            .unwrap();
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
        assert_eq!(info.failed_answer, Some(3));

        // Not again for the same answer, but for a new one.
        assert!(!poll(1).await);
        set_comments(&(answer + &comment_line(4, "me", "OWNER", "Try again")));
        assert!(poll(1).await);
        assert_eq!(reports(), 3);

        std::fs::write(home.join("state"), "closed").unwrap();
        set_comments(&comment_line(5, "me", "OWNER", "Never mind"));
        assert!(!poll(1).await, "the issue is closed");
    }

    /// A Minion whose monitor ended with a question open on its PR is woken for
    /// the answer, and for nothing else.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_wakes_minion_for_answer_on_pr() {
        let test = "commands::lab::tests::test_lab_wakes_minion_for_answer_on_pr";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
case "$*" in
    *graphql*) exit 1 ;;
    *issues/9/comments*) cat "$HOME/comments" ;;
    *pulls/9/reviews*) ;;
    *issues/9/labels*DELETE*)
        if [ -f "$HOME/keep_label" ]; then echo "HTTP 403" >&2; exit 1; fi
        : > "$HOME/unlabelled" ;;
    *pulls/9*)
        state=open; [ -f "$HOME/closed" ] && state=closed
        echo '{"state":"'$state'","merged":false,"mergeable":false,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z","labels":[{"name":"gru:waiting"}]}' ;;
esac
"#,
        )
        .unwrap();
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.pr = Some("9".to_string());
                info.attempt_count = 0;
                info.timeout_deadline = None;
                info.set_phase(OrchestrationPhase::Completed);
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
        let failed = comment_line(2, "me", "OWNER", "B");
        let stranger = comment_line(3, "eve", "NONE", "A");
        for (more, expected) in [
            // The PR has a conflict, but that has to wait for the answer.
            (String::new(), OrchestrationPhase::Completed),
            (
                comment_line(4, "me", "OWNER", "B, really"),
                OrchestrationPhase::MonitoringPr,
            ),
        ] {
            std::fs::write(home.join("comments"), format!("{failed}{stranger}{more}")).unwrap();
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            find_minions_needing_wake(&config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap();
            assert_eq!(info.orchestration_phase, expected);
        }
        let minions = with_registry(|reg| {
            reg.update("M001", |i| i.set_phase(OrchestrationPhase::Completed))?;
            Ok(reg.list())
        })
        .await
        .unwrap();
        assert!(
            minion_has_pr_entry_with(&minions, "o/r", "9", |_| false),
            "the sweep leaves the PR to the Minion"
        );

        // Closed while no monitor was running.
        std::fs::write(home.join("closed"), "").unwrap();
        for label_stays in [true, false] {
            let keep = home.join("keep_label");
            if label_stays {
                std::fs::write(&keep, "").unwrap();
            } else {
                std::fs::remove_file(&keep).unwrap();
            }
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            find_minions_needing_wake(&config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap();
            assert_eq!(info.pr_question, None);
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
            assert_eq!(info.waiting_label_left, label_stays);
            assert_eq!(home.join("unlabelled").exists(), !label_stays);
        }
    }

    /// A finished Minion is woken by a maintainer's review, but not by an
    /// outsider's, even one that is signed like a Minion's. Conversation comments
    /// alone wake nobody, whoever wrote them; the same text is served as one to
    /// notice if that changes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_does_not_wake_minion_for_outside_feedback() {
        let test = "commands::lab::tests::test_lab_does_not_wake_minion_for_outside_feedback";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
case "$*" in
    *graphql*) echo 'HTTP 404: Not Found' >&2; exit 1 ;;
    *issues/9/comments*|*pulls/9/reviews*) cat "$HOME/feedback" ;;
    *pulls/9*)
        echo '{"state":"open","merged":false,"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z"}' ;;
esac
"#,
        )
        .unwrap();
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.pr = Some("9".to_string());
                info.attempt_count = 0;
                info.timeout_deadline = None;
                info.answer_pending = false;
                info.last_review_check_time = Some("2026-01-01T00:00:00Z".parse().unwrap());
                info.set_phase(OrchestrationPhase::Completed);
            })
        })
        .await
        .unwrap();
        for (association, expected) in [
            ("NONE", OrchestrationPhase::Completed),
            ("OWNER", OrchestrationPhase::MonitoringPr),
        ] {
            let at = "2026-01-02T00:00:00Z";
            let feedback = serde_json::json!({
                "id": 5, "state": "CHANGES_REQUESTED", "submitted_at": at, "created_at": at,
                "body": "Do it\n\n<!-- gru -->\n\n<sub>🤖 M002</sub>",
                "user": {"login": "someone", "type": "User"}, "author_association": association,
            });
            std::fs::write(home.join("feedback"), feedback.to_string()).unwrap();
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            find_minions_needing_wake(&config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap();
            assert_eq!(info.orchestration_phase, expected, "{association}");
        }
    }

    /// Billing can take longer to fix than a monitor runs. The Lab then unblocks
    /// the PR if the rerun checks pass, and wakes the Minion only if they fail.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_settles_refused_ci() {
        use crate::minion_registry::CiRefusal;
        let test = "commands::lab::tests::test_lab_settles_refused_ci";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
at=2026-01-01T00:00:00Z
[ -f "$HOME/recent" ] && at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
updated=2026-01-01T00:00:00Z
[ -f "$HOME/pushed" ] && updated=$(date -u +%Y-%m-%dT%H:%M:%SZ)
state=OPEN
[ -f "$HOME/merged" ] && state=MERGED
[ -f "$HOME/closed" ] && state=CLOSED
case "$*" in
    "pr view"*headRefOid*) echo "abc $state $updated" ;;
    "issue view"*) printf '{"title":"t","body":"","labels":[{"name":"%s"}]}\n' "$(cat "$HOME/issue_label")" ;;
    *check-runs/5/annotations*)
        [ -f "$HOME/refused" ] && echo '[{"message":"The job was not started because of a billing issue."}]' || echo '[]' ;;
    *check-runs*) read -r result < "$HOME/result"
        [ "$result" = none ] ||
            echo '{"id":5,"name":"test","status":"completed","conclusion":"'$result'","completed_at":"'$at'"}' ;;
    *statusCheckRollup*) echo '{}' ;;
    *graphql*) exit 1 ;;
    *pulls/9/reviews*) ;;
    "pr comment"*|*-label*) if [ -f "$HOME/offline" ]; then echo "HTTP 403" >&2; exit 1; fi ;;
    *pulls/9*)
        merged=false; [ -f "$HOME/merged" ] && merged=true
        echo '{"state":"open","merged":'$merged',"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z"}' ;;
esac
"#,
        )
        .unwrap();
        let refusal = CiRefusal {
            check: "test".to_string(),
            message: "The job was not started because of a billing issue.".to_string(),
            commented: true,
            labelled: true,
            fix_runs: 1,
            failed: false,
        };
        // Polls once, and returns the Minion and the `gh` calls that write.
        async fn scan(
            home: &Path,
            config: &LabConfig,
            refusal: &CiRefusal,
            change: impl FnOnce(&mut MinionInfo) + Send + 'static,
        ) -> (MinionInfo, String) {
            let refusal = refusal.clone();
            with_registry(move |reg| {
                reg.update("M001", |info| {
                    info.pr = Some("9".to_string());
                    info.pr_merged = false;
                    info.attempt_count = 0;
                    info.answer_pending = false;
                    info.timeout_deadline = None;
                    info.quota_paused_until = None;
                    info.set_phase(OrchestrationPhase::Completed);
                    info.ci_refusal = Some(refusal);
                    change(info);
                })
            })
            .await
            .unwrap();
            let _ = std::fs::remove_file(home.join("gh.calls"));
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            reconcile_refused_ci(config, &mut HashMap::new(), &stop)
                .await
                .unwrap();
            find_minions_needing_wake(config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap();
            let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap_or_default();
            let edits = calls
                .lines()
                .filter(|c| c.contains("-label") || c.starts_with("pr comment"));
            (info, edits.collect::<Vec<_>>().join("\n"))
        }
        let set = |file: &str, text: &str| std::fs::write(home.join(file), text).unwrap();
        let unset = |file: &str| std::fs::remove_file(home.join(file)).unwrap();
        let expired = |info: &mut MinionInfo| {
            info.timeout_deadline = Some(Utc::now() - chrono::Duration::minutes(1));
        };

        set("issue_label", "gru:blocked");
        set("result", "failure\n");
        set("refused", "");
        let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
        assert_eq!(info.ci_refusal.as_ref(), Some(&refusal));
        assert_eq!(edits, "");
        assert!(
            minion_has_pr_entry_with(&[("M001".into(), info)], "o/r", "9", |_| false),
            "the sweep leaves the PR alone"
        );

        // The monitor ended before the comment could be posted, and so far the
        // Lab can't post it either.
        let unreported = CiRefusal {
            commented: false,
            labelled: false,
            ..refusal.clone()
        };
        set("offline", "");
        let (info, _) = scan(&home, &config, &unreported, |_| {}).await;
        assert_eq!(info.ci_refusal.as_ref(), Some(&unreported));
        unset("offline");
        let (info, edits) = scan(&home, &config, &unreported, |_| {}).await;
        assert_eq!(info.ci_refusal.as_ref(), Some(&refusal));
        assert!(edits.contains("pr comment 9 "), "{edits}");
        assert!(edits.contains("pr edit 9 --repo o/r --add-label gru:blocked"));
        assert!(edits.contains("issue edit 42 --repo o/r --add-label gru:blocked"));

        // The monitor removes the label before it starts the fix.
        unset("refused");
        let (info, _) = scan(&home, &config, &refusal, |_| {}).await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::MonitoringPr);
        assert_eq!(info.ci_refusal.unwrap().fix_runs, 1);
        let (info, _) = scan(&home, &config, &refusal, expired).await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);

        // Just after a push, the only check registered so far has passed, or
        // there is none, or only an old one.
        set("result", "success\n");
        set("recent", "");
        let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
        assert!(info.ci_refusal.is_some());
        assert_eq!(edits, "");
        unset("recent");
        set("pushed", "");
        for result in ["success\n", "none\n"] {
            set("result", result);
            let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
            assert!(info.ci_refusal.is_some());
            assert_eq!(edits, "");
        }
        unset("pushed");

        // A Minion that couldn't be woken any more is settled too. With `none`,
        // the workflow is gone.
        for result in ["none\n", "success\n"] {
            set("result", result);
            let (info, edits) = scan(&home, &config, &refusal, |info| {
                info.attempt_count = 3;
                info.quota_paused_until = Some(Utc::now() + chrono::Duration::hours(1));
            })
            .await;
            assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
            assert_eq!(info.ci_refusal, None);
            assert!(
                edits.contains("pr edit 9 --repo o/r --remove-label gru:blocked"),
                "{edits}"
            );
            assert!(edits.contains("issue edit 42"), "{edits}");
            assert!(edits.contains("--add-label gru:done"), "{edits}");
        }

        // The issue was put back to work meanwhile.
        for label in ["gru:todo", "gru:in-progress", "gru:failed", "gru:waiting"] {
            set("issue_label", label);
            let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
            assert_eq!(info.ci_refusal, None);
            assert!(edits.contains("pr edit 9"), "{edits}");
            assert!(!edits.contains("issue edit"), "{edits}");
        }
        set("issue_label", "gru:blocked");

        // Merged by hand while GitHub still refuses to run CI.
        set("result", "failure\n");
        for file in ["refused", "merged", "offline"] {
            set(file, "");
        }
        let (info, _) = scan(&home, &config, &refusal, |_| {}).await;
        assert!(info.ci_refusal.is_some(), "tried again later");
        unset("offline");
        // The wake scan may have noticed the merge before.
        let (info, edits) = scan(&home, &config, &refusal, |info| info.pr_merged = true).await;
        assert_eq!(info.ci_refusal, None);
        assert!(edits.contains("--remove-label gru:blocked"), "{edits}");

        // A closed PR may be reopened.
        unset("merged");
        set("closed", "");
        let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
        assert_eq!(info.ci_refusal, Some(refusal.clone()));
        assert_eq!(edits, "");
        unset("closed");

        // Blocked again, but by a newer Minion on the same issue.
        unset("refused");
        set("result", "success\n");
        with_registry(|reg| {
            let mut newer = reg.get("M001").cloned().unwrap();
            newer.started_at += chrono::Duration::hours(1);
            newer.pr = Some("10".to_string());
            newer.ci_refusal = None;
            reg.register("M002".to_string(), newer)
        })
        .await
        .unwrap();
        let (info, edits) = scan(&home, &config, &refusal, |_| {}).await;
        assert_eq!(info.ci_refusal, None);
        assert!(edits.contains("pr edit 9"), "{edits}");
        assert!(!edits.contains("issue edit"), "{edits}");
    }

    /// Without a monitor, the Lab wakes the Minion for a question on its PR that
    /// timed out. The `--timeout` deadline still holds.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_wakes_minion_after_question_timeout_on_pr() {
        let test = "commands::lab::tests::test_lab_wakes_minion_after_question_timeout_on_pr";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    *graphql*) exit 1 ;;
    *issues/9/comments*) ;;
    *pulls/9/reviews*) ;;
    *pulls/9*) echo '{"state":"open","merged":false,"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z"}' ;;
esac
"#,
        )
        .unwrap();
        // Scans for a question asked `mins` minutes ago. Returns the Minion.
        async fn scan(
            config: &LabConfig,
            mins: i64,
            failed_answer: Option<u64>,
            expired: bool,
        ) -> MinionInfo {
            with_registry(move |reg| {
                reg.update("M001", |info| {
                    info.pr = Some("9".to_string());
                    info.attempt_count = 0;
                    info.timeout_deadline =
                        expired.then(|| Utc::now() - chrono::Duration::minutes(1));
                    info.set_phase(OrchestrationPhase::Completed);
                    info.pr_question = Some(crate::minion_registry::PrQuestion {
                        n: 1,
                        text: "A or B?".to_string(),
                        comment_id: Some(1),
                        failed_answer,
                        asked_at: Some(Utc::now() - chrono::Duration::minutes(mins)),
                        other_input: false,
                    });
                })
            })
            .await
            .unwrap();
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            find_minions_needing_wake(config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap()
        }

        for (mins, failed, phase) in [
            (29, None, OrchestrationPhase::Completed),
            (31, None, OrchestrationPhase::MonitoringPr),
            // The default was tried already.
            (31, Some(1), OrchestrationPhase::Completed),
        ] {
            let info = scan(&config, mins, failed, false).await;
            assert_eq!(info.orchestration_phase, phase, "{mins} {failed:?}");
        }

        let info = scan(&config, 31, None, true).await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
        let failed = info.pr_question.unwrap().failed_answer;
        assert_eq!(failed, Some(1), "reported once");
        let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap();
        assert_eq!(calls.matches("gru resume M001 --timeout").count(), 1);

        // Turned off since the Lab started: the monitor would only wait.
        std::fs::write(
            home.join(".gru/config.toml"),
            "[agent]\nquestion_timeout = \"none\"\n",
        )
        .unwrap();
        let info = scan(&config, 31, None, false).await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
    }

    /// An answer after the `--timeout` deadline doesn't fail the Minion.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_late_answer_on_pr_is_reported_once() {
        let test = "commands::lab::tests::test_late_answer_on_pr_is_reported_once";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        std::fs::write(
            home.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/gh.calls"
case "$*" in
    "issue comment"*) [ ! -f "$HOME/offline" ] ;;
    *graphql*) exit 1 ;;
    *issues/42" --cache"*) echo open ;;
    *issues/9/comments*) cat "$HOME/comments" ;;
    *pulls/9/reviews*) ;;
    *pulls/9*" --jq"*) echo open ;;
    *pulls/9*) echo '{"state":"open","merged":false,"mergeable":true,"user":{"login":"me"},"head":{"sha":"abc"},"base":{"ref":"main"},"created_at":"2026-01-01T00:00:00Z"}' ;;
esac
"#,
        )
        .unwrap();
        // The monitor was interrupted after the deadline.
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.pr = Some("9".to_string());
                info.attempt_count = 0;
                info.answer_pending = false;
                info.set_phase(OrchestrationPhase::MonitoringPr);
                info.pr_question = Some(crate::minion_registry::PrQuestion {
                    n: 1,
                    text: "A or B?".to_string(),
                    comment_id: Some(1),
                    failed_answer: None,
                    asked_at: None,
                    other_input: false,
                });
            })
        })
        .await
        .unwrap();
        let get = || async {
            with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
                .await
                .unwrap()
        };
        let candidate = ResumableMinion {
            minion_id: "M001".to_string(),
            info: get().await,
        };
        assert!(!should_resume_candidate(&candidate, "github.com", 3).await);
        assert_eq!(
            get().await.orchestration_phase,
            OrchestrationPhase::Completed
        );

        // Scans, and returns how many notices were attempted so far.
        let scan = || async {
            let (mut times, mut session) = (HashMap::new(), HashSet::new());
            let stop = AtomicBool::new(false);
            find_minions_needing_wake(&config, 3, &mut times, &mut session, &stop)
                .await
                .unwrap();
            let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap();
            assert!(!calls.contains("gru:failed"), "{calls}");
            calls.matches("gru resume M001 --timeout").count()
        };
        std::fs::write(home.join("comments"), "").unwrap();
        assert_eq!(scan().await, 0, "no answer yet");

        std::fs::write(home.join("comments"), comment_line(4, "me", "OWNER", "B")).unwrap();
        std::fs::write(home.join("offline"), "").unwrap();
        assert_eq!(scan().await, 1);
        std::fs::remove_file(home.join("offline")).unwrap();
        assert_eq!(scan().await, 2, "the first one wasn't posted");
        assert_eq!(scan().await, 2, "once per answer");
        let info = get().await;
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Completed);
        assert_eq!(info.pr_question.unwrap().failed_answer, Some(4));

        // The question is gone too.
        with_registry(|reg| {
            reg.update("M001", |info| {
                let question = info.pr_question.as_mut().unwrap();
                question.comment_id = None;
                question.failed_answer = None;
            })
        })
        .await
        .unwrap();
        assert_eq!(scan().await, 3);
        assert_eq!(scan().await, 3);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_resumes_after_question_timeout_once() {
        let test = "commands::lab::tests::test_lab_resumes_after_question_timeout_once";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, mut config) = waiting_minion_fixture().await;
        let ask = |mins_ago: i64| {
            let question = serde_json::json!({
                "id": 1, "author": "me", "author_type": "User", "association": "OWNER",
                "body": "<!-- gru:question minion_id=M001 n=1 -->\nM001 asks\n\nA or B?",
                "created_at": Utc::now() - chrono::Duration::minutes(mins_ago),
            });
            std::fs::write(home.join("comments"), question.to_string()).unwrap();
        };
        // Polls, and returns the replies of the resumes it started.
        async fn poll(config: &LabConfig) -> Vec<u64> {
            let mut retries = RetryQueue::new(3, 0);
            let mut children = Vec::new();
            resume_answered_minions(
                config,
                &mut children,
                &mut 1,
                3,
                &mut HashSet::new(),
                &mut retries,
            )
            .await
            .unwrap();
            let mut replies = Vec::new();
            for child in &mut children {
                let status = child.child.wait().await.unwrap();
                let resumed = child.resumed_minion.as_ref().unwrap();
                let answer = resumed.answer.as_ref().unwrap();
                handle_answer_resume_exit(resumed, answer, status, &mut retries).await;
                replies.push(answer.reply);
            }
            replies
        }

        ask(29);
        assert!(poll(&config).await.is_empty(), "not yet");
        ask(31);
        let default = config.agent.question_timeout;
        config.agent.question_timeout = crate::config::QuestionTimeout(None);
        assert!(poll(&config).await.is_empty(), "turned off");
        config.agent.question_timeout = default;
        assert_eq!(poll(&config).await, [1]);

        // The resume failed: that is reported, and not tried again.
        let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap();
        assert_eq!(calls.matches("gru:resume-failed").count(), 1, "{calls}");
        assert!(poll(&config).await.is_empty());
        let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
            .await
            .unwrap();
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
        assert_eq!(info.failed_answer, Some(1));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_lab_reports_missing_question_once() {
        let test = "commands::lab::tests::test_lab_reports_missing_question_once";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        let (home, config) = waiting_minion_fixture().await;
        let answer = comment_line(3, "me", "OWNER", "A");
        std::fs::write(home.join("comments"), &answer).unwrap();
        let mut retries = RetryQueue::new(3, 0);
        // Polls, and returns how many notices were attempted so far.
        async fn poll(config: &LabConfig, retries: &mut RetryQueue) -> usize {
            let mut children = Vec::new();
            let resumed = resume_answered_minions(
                config,
                &mut children,
                &mut 1,
                3,
                &mut HashSet::new(),
                retries,
            )
            .await
            .unwrap();
            assert_eq!((resumed, children.len()), (0, 0));
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let calls = std::fs::read_to_string(home.join("gh.calls")).unwrap();
            calls.matches("gru:question-missing").count()
        }

        assert_eq!(poll(&config, &mut retries).await, 0, "maybe not listed yet");
        with_registry(|reg| {
            reg.update("M001", |info| {
                info.last_activity = Utc::now() - chrono::Duration::minutes(6)
            })
        })
        .await
        .unwrap();

        std::fs::write(home.join("offline"), "").unwrap();
        assert_eq!(poll(&config, &mut retries).await, 1);
        std::fs::remove_file(home.join("offline")).unwrap();
        assert_eq!(poll(&config, &mut retries).await, 1, "held back");
        retries.clear_report_hold("M001");
        assert_eq!(poll(&config, &mut retries).await, 2);

        // Once the notice is on the issue, a restarted Lab knows, too.
        let notice = "<!-- gru:question-missing minion_id=M001 n=1 -->\ngone";
        let comments = answer + &comment_line(4, "me", "OWNER", notice);
        std::fs::write(home.join("comments"), comments).unwrap();
        assert_eq!(poll(&config, &mut RetryQueue::new(3, 0)).await, 2);
        let info = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
            .await
            .unwrap();
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Waiting);
        assert_eq!(info.failed_answer, None);
    }

    #[test]
    fn test_find_waiting_owner() {
        let worktree = tempfile::tempdir().unwrap();
        let mut waiting = make_resumable("M001", "fotoetienne/gru", Some(42)).info;
        waiting.worktree = worktree.path().to_path_buf();
        waiting.set_phase(OrchestrationPhase::Waiting);
        let owner = |minions: &[&MinionInfo]| {
            let minions: Vec<_> = minions
                .iter()
                .enumerate()
                .map(|(i, info)| (format!("M{i:03}"), (*info).clone()))
                .collect();
            find_waiting_owner(&minions)
        };
        assert_eq!(owner(&[&waiting]), Some("M000".to_string()));

        let mut gone = waiting.clone();
        gone.worktree = worktree.path().join("missing");
        assert_eq!(owner(&[&gone]), None);
        // A Minion started later (`--force-new`) replaced it.
        let mut newer = waiting.clone();
        newer.set_phase(OrchestrationPhase::RunningAgent);
        newer.last_activity += chrono::Duration::seconds(1);
        assert_eq!(owner(&[&waiting, &newer]), None);
        // A one-shot Minion doesn't.
        newer.command = "prompt".to_string();
        assert_eq!(owner(&[&waiting, &newer]), Some("M000".to_string()));
    }

    #[test]
    fn test_quota_paused_minion_ids_skips_terminal_and_unpaused() {
        let mut paused = make_resumable("M001", "fotoetienne/gru", Some(42)).info;
        paused.quota_paused_until = Some(Utc::now());
        let mut plain = paused.clone();
        plain.quota_paused_until = None;
        let mut done = paused.clone();
        done.orchestration_phase = OrchestrationPhase::Failed;
        let ids = quota_paused_minion_ids(&[
            ("M001".to_string(), paused),
            ("M002".to_string(), plain),
            ("M003".to_string(), done),
        ]);
        assert_eq!(ids, vec!["M001".to_string()]);
    }

    #[test]
    fn test_quota_waits_reset_after_long_run() {
        let short = QUOTA_WAIT_PROGRESS_THRESHOLD - Duration::from_secs(1);
        assert_eq!(quota_waits_before(7, short), 7);
        assert_eq!(quota_waits_before(7, QUOTA_WAIT_PROGRESS_THRESHOLD), 0);
        assert_eq!(quota_waits_before(0, Duration::from_secs(3600)), 0);
    }

    #[test]
    fn test_held_for_quota_waits_for_agent_phase_and_pending_retry() {
        let config = test_lab_config(vec!["fotoetienne/gru"]);
        let until = Utc::now() + chrono::Duration::hours(1);
        let paused_claude = |t: &QuotaTarget| (t.backend == "claude").then_some(until);
        let empty = RetryQueue::new(3, 300);

        // RunningAgent on a paused backend: hold.
        let candidate = make_resumable("M001", "fotoetienne/gru", Some(42));
        assert!(held_for_quota(&config, &candidate, &empty, paused_claude));
        // Not paused: resume.
        assert!(!held_for_quota(&config, &candidate, &empty, |_| None));

        // Monitoring a PR: resume anyway (CI fixes can use the fallback).
        let mut monitoring = make_resumable("M002", "fotoetienne/gru", Some(43));
        monitoring.info.orchestration_phase = OrchestrationPhase::MonitoringPr;
        assert!(!held_for_quota(&config, &monitoring, &empty, paused_claude));

        // A pending Lab retry owns the issue, paused or not.
        let mut queue = RetryQueue::new(3, 300);
        queue.enqueue_quota_wait(
            "github.com",
            "fotoetienne",
            "gru",
            42,
            0,
            0,
            Utc::now(),
            &builtin("claude"),
            "quota",
            labels::TODO,
        );
        assert!(held_for_quota(&config, &candidate, &queue, |_| None));

        // Only quota-paused Minions are reclaimed before resuming.
        assert_eq!(quota_reclaim_target(&candidate), None);
        let mut paused = make_resumable("M004", "fotoetienne/gru", Some(45));
        paused.info.quota_paused_until = Some(Utc::now());
        assert_eq!(
            quota_reclaim_target(&paused),
            Some(("fotoetienne", "gru", 45))
        );
        // A Minion monitoring a PR keeps its claim; never reclaimed/rolled back.
        let mut monitoring_paused = make_resumable("M005", "fotoetienne/gru", Some(46));
        monitoring_paused.info.quota_paused_until = Some(Utc::now());
        monitoring_paused.info.orchestration_phase = OrchestrationPhase::MonitoringPr;
        assert_eq!(quota_reclaim_target(&monitoring_paused), None);

        // A direct resume that just stopped on quota is held for its minimum
        // wait even once the shared pause file is gone.
        let mut queue = RetryQueue::new(3, 300);
        let other = make_resumable("M003", "fotoetienne/gru", Some(44));
        queue.record_resume_quota_wait("M003", Utc::now() + chrono::Duration::minutes(5));
        assert!(held_for_quota(&config, &other, &queue, |_| None));
        queue.clear_resume_quota_waits("M003");
        assert!(!held_for_quota(&config, &other, &queue, |_| None));
    }

    // --- gru do / gru resume command construction (the lab -> worker handoff) ---

    #[test]
    fn test_build_do_command_forwards_non_claude_agent() {
        let cmd = build_do_command(Path::new("/usr/local/bin/gru"), "42", "codex", None);
        let inner = cmd.as_std();
        let args: Vec<&std::ffi::OsStr> = inner.get_args().collect();
        assert!(args.contains(&"--agent".as_ref()));
        assert!(args.contains(&"codex".as_ref()));
        // No explicit config path given → GRU_CONFIG_PATH must be explicitly
        // removed (None), not merely absent, so a value inherited from lab's
        // own environment isn't passed through to a child lab doesn't control.
        assert!(inner
            .get_envs()
            .any(|(k, v)| k == "GRU_CONFIG_PATH" && v.is_none()));
    }

    fn per_repo_lab_config() -> LabConfig {
        let mut config = test_lab_config(vec!["fotoetienne/gru", "fotoetienne/barehand"]);
        config.agent.profiles.insert(
            "agy-high".to_string(),
            toml::from_str("backend = \"antigravity\"").unwrap(),
        );
        config.repos.insert(
            "fotoetienne/barehand".to_string(),
            crate::config::RepoConfig {
                agent: Some("agy-high".to_string()),
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn test_monitored_repo_lines_show_resolved_agent() {
        let config = per_repo_lab_config();
        assert_eq!(
            monitored_repo_lines(&config),
            vec![
                "  • fotoetienne/gru (agent: claude)".to_string(),
                "  • fotoetienne/barehand (agent: agy-high)".to_string(),
            ]
        );
    }

    #[test]
    fn test_lab_dispatch_forwards_per_repo_agent() {
        // Mirrors what spawn_for_candidate_issues / dispatch_due_retries pass
        // to spawn_minion for a repo with a [repos.*] override.
        let config = per_repo_lab_config();
        let agent = config.default_agent_for_repo("github.com", "FotoEtienne", "barehand");
        let cmd = build_do_command(Path::new("/usr/local/bin/gru"), "42", agent, None);
        let args: Vec<&std::ffi::OsStr> = cmd.as_std().get_args().collect();
        let pos = args.iter().position(|a| *a == "--agent").unwrap();
        assert_eq!(args[pos + 1], "agy-high");

        assert_eq!(
            config.default_agent_for_repo("github.com", "fotoetienne", "gru"),
            "claude"
        );
    }

    #[test]
    fn test_build_do_command_sets_gru_config_path_when_given() {
        let config_path = Path::new("/tmp/custom-gru-config.toml");
        let cmd = build_do_command(
            Path::new("/usr/local/bin/gru"),
            "42",
            "claude",
            Some(config_path),
        );
        let inner = cmd.as_std();
        let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = inner.get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == "GRU_CONFIG_PATH" && *v == Some(config_path.as_os_str())));
    }

    #[test]
    fn test_build_resume_command_sets_gru_config_path_when_given() {
        let config_path = Path::new("/tmp/custom-gru-config.toml");
        let cmd = build_resume_command(Path::new("/usr/local/bin/gru"), "M001", Some(config_path));
        let inner = cmd.as_std();
        let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = inner.get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == "GRU_CONFIG_PATH" && *v == Some(config_path.as_os_str())));
    }

    #[test]
    fn test_build_resume_command_omits_gru_config_path_by_default() {
        let cmd = build_resume_command(Path::new("/usr/local/bin/gru"), "M001", None);
        let inner = cmd.as_std();
        // Explicitly removed (None), not merely absent — see build_do_command's
        // equivalent test above for why that distinction matters.
        assert!(inner
            .get_envs()
            .any(|(k, v)| k == "GRU_CONFIG_PATH" && v.is_none()));
    }

    #[test]
    fn test_log_path_github_com() {
        assert_eq!(
            format_log_name("github.com", "owner/repo", 42),
            "owner-repo-issue-42.log"
        );
    }

    #[test]
    fn test_log_path_ghe_includes_host() {
        assert_eq!(
            format_log_name("ghe.netflix.net", "corp/service", 42),
            "ghe-netflix-net-corp-service-issue-42.log"
        );
    }

    #[test]
    fn test_log_path_host_with_port_is_sanitized() {
        assert_eq!(
            format_log_name("ghe.example.com:8443", "org/app", 7),
            "ghe-example-com-8443-org-app-issue-7.log"
        );
    }

    // --- issue URL construction tests ---

    #[test]
    fn test_issue_ref_builds_full_github_url() {
        let url =
            crate::github::build_issue_url_with_host("fotoetienne/gru", "github.com", 42).unwrap();
        assert_eq!(url, "https://github.com/fotoetienne/gru/issues/42");
    }

    #[test]
    fn test_issue_ref_builds_ghe_url() {
        let url =
            crate::github::build_issue_url_with_host("corp/some-service", "ghe.netflix.net", 99)
                .unwrap();
        assert_eq!(url, "https://ghe.netflix.net/corp/some-service/issues/99");
    }

    #[test]
    fn test_build_issue_url_with_host_rejects_invalid() {
        assert!(crate::github::build_issue_url_with_host("", "github.com", 1).is_none());
        assert!(crate::github::build_issue_url_with_host("justrepo", "github.com", 1).is_none());
        assert!(crate::github::build_issue_url_with_host("/repo", "github.com", 1).is_none());
        assert!(crate::github::build_issue_url_with_host("owner/", "github.com", 1).is_none());
    }

    // --- configured_repos / host_for_repo tests ---

    fn test_lab_config(repos: Vec<&str>) -> LabConfig {
        let mut config = LabConfig::default();
        config.daemon.repos = repos.into_iter().map(String::from).collect();
        config.daemon.max_slots = 2;
        config
    }

    #[test]
    fn test_configured_repos_basic() {
        let config = test_lab_config(vec!["owner/repo1", "owner/repo2"]);
        let repos = configured_repos(&config);
        assert_eq!(repos.len(), 2);
        assert!(repos.contains("owner/repo1"));
        assert!(repos.contains("owner/repo2"));
    }

    #[test]
    fn test_configured_repos_with_host() {
        let config = test_lab_config(vec!["ghe.corp.com/owner/repo1", "owner/repo2"]);
        let repos = configured_repos(&config);
        assert_eq!(repos.len(), 2);
        assert!(repos.contains("owner/repo1"));
        assert!(repos.contains("owner/repo2"));
    }

    #[test]
    fn test_configured_repos_skips_invalid() {
        let config = test_lab_config(vec!["owner/repo1", "invalid", ""]);
        let repos = configured_repos(&config);
        assert_eq!(repos.len(), 1);
        assert!(repos.contains("owner/repo1"));
    }

    #[test]
    fn test_host_for_repo_github_com() {
        let config = test_lab_config(vec!["owner/repo1"]);
        assert_eq!(
            host_for_repo(&config, "owner/repo1"),
            Some("github.com".to_string())
        );
    }

    #[test]
    fn test_host_for_repo_ghe() {
        let config = test_lab_config(vec!["ghe.corp.com/owner/repo1"]);
        assert_eq!(
            host_for_repo(&config, "owner/repo1"),
            Some("ghe.corp.com".to_string())
        );
    }

    #[test]
    fn test_host_for_repo_not_found() {
        let config = test_lab_config(vec!["owner/repo1"]);
        assert_eq!(host_for_repo(&config, "other/repo"), None);
    }

    #[tokio::test]
    async fn test_reap_children_removes_exited_process() {
        // Spawn a process that exits immediately with code 1
        let child = tokio::process::Command::new("false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let mut children = vec![SpawnedChild {
            child,
            resumed_minion: None,
            spawn_meta: None,
        }];

        // Poll until the process has actually exited instead of a fixed sleep,
        // which is flaky on loaded CI machines.
        let mut exited = false;
        for _ in 0..100 {
            if children[0]
                .child
                .try_wait()
                .expect("failed to check child process status")
                .is_some()
            {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(exited, "child process did not exit within 1s timeout");

        let mut retry_queue = RetryQueue::new(3, 300);
        reap_children(
            &LabConfig::default(),
            &mut children,
            &mut retry_queue,
            &mut HashSet::new(),
        )
        .await;
        assert!(children.is_empty(), "Exited child should be reaped");
    }

    #[tokio::test]
    async fn test_reap_children_keeps_running_process() {
        // Spawn a process that sleeps for a while
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let mut children = vec![SpawnedChild {
            child,
            resumed_minion: None,
            spawn_meta: None,
        }];

        let mut retry_queue = RetryQueue::new(3, 300);
        reap_children(
            &LabConfig::default(),
            &mut children,
            &mut retry_queue,
            &mut HashSet::new(),
        )
        .await;
        assert_eq!(children.len(), 1, "Running child should not be reaped");

        // Clean up
        children[0].child.kill().await.ok();
        children[0].child.wait().await.ok();
    }

    #[tokio::test]
    async fn test_candidate_already_tracked_skips_pending_retry_and_tracked_child() {
        let mut queue = RetryQueue::new(3, 300);
        let empty: Vec<SpawnedChild> = Vec::new();
        assert!(!candidate_already_tracked(
            &queue,
            &empty,
            "github.com",
            "o",
            "r",
            42
        ));

        // Pending retry: skipped.
        queue.enqueue_quota_wait(
            "github.com",
            "o",
            "r",
            42,
            1,
            2,
            Utc::now() + chrono::Duration::hours(1),
            &builtin("claude"),
            "quota",
            labels::TODO,
        );
        assert!(candidate_already_tracked(
            &queue,
            &empty,
            "github.com",
            "o",
            "r",
            42
        ));
        // Other issue / repo / host are not affected.
        assert!(!candidate_already_tracked(
            &queue,
            &empty,
            "github.com",
            "o",
            "r",
            43
        ));
        assert!(!candidate_already_tracked(
            &queue,
            &empty,
            "github.com",
            "o",
            "other",
            42
        ));
        assert!(!candidate_already_tracked(
            &queue,
            &empty,
            "ghe.corp.com",
            "o",
            "r",
            42
        ));

        // Tracked child: skipped without a retry entry.
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut children = vec![SpawnedChild {
            child,
            resumed_minion: None,
            spawn_meta: Some(SpawnMeta {
                host: "github.com".to_string(),
                owner: "o".to_string(),
                repo: "r".to_string(),
                issue_number: 7,
                ready_label: labels::TODO.to_string(),
                spawned_at: Instant::now(),
                retry_attempt: 0,
                quota_target: builtin("claude"),
                quota_waits: 0,
            }),
        }];
        let fresh = RetryQueue::new(3, 300);
        assert!(candidate_already_tracked(
            &fresh,
            &children,
            "github.com",
            "o",
            "r",
            7
        ));
        assert!(!candidate_already_tracked(
            &fresh,
            &children,
            "github.com",
            "o",
            "r",
            8
        ));
        assert!(!candidate_already_tracked(
            &fresh,
            &children,
            "ghe.corp.com",
            "o",
            "r",
            7
        ));
        assert!(!candidate_already_tracked(
            &fresh,
            &children,
            "github.com",
            "other",
            "r",
            7
        ));
        assert!(!candidate_already_tracked(
            &fresh,
            &children,
            "github.com",
            "o",
            "other",
            7
        ));

        children[0].child.kill().await.ok();
        children[0].child.wait().await.ok();
    }

    #[test]
    fn test_spawn_meta_tracks_issue_metadata() {
        let meta = SpawnMeta {
            host: "github.com".to_string(),
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),

            issue_number: 42,
            ready_label: "gru:todo".to_string(),
            spawned_at: Instant::now(),
            retry_attempt: 0,
            quota_target: builtin("claude"),
            quota_waits: 0,
        };
        assert_eq!(meta.issue_number, 42);
        assert!(meta.spawned_at.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn test_shutdown_children_detach_leaves_process_running() {
        // Spawn a process that sleeps
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let pid = child.id().unwrap();

        let mut children = vec![SpawnedChild {
            child,
            resumed_minion: None,
            spawn_meta: None,
        }];

        // Default shutdown (detach mode) should NOT kill the process
        shutdown_children(&mut children, false).await;

        // Process should still be alive
        assert!(
            is_process_alive(pid),
            "Process should still be running after detach shutdown"
        );

        // Clean up: kill and reap the process to avoid leaving a zombie
        children[0].child.kill().await.ok();
        children[0].child.wait().await.ok();
    }

    #[tokio::test]
    async fn test_shutdown_children_stop_kills_process() {
        // Spawn a process that sleeps
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let pid = child.id().unwrap();

        let mut children = vec![SpawnedChild {
            child,
            resumed_minion: None,
            spawn_meta: None,
        }];

        // Stop mode should kill the process
        shutdown_children(&mut children, true).await;

        // Give a moment for the process to be reaped
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Process should be dead
        assert!(
            !is_process_alive(pid),
            "Process should be dead after stop shutdown"
        );
    }

    // --- find_wake_candidates tests ---

    fn make_completed_minion(pr: Option<&str>, attempt_count: u32) -> MinionInfo {
        make_completed_minion_with_command(pr, attempt_count, "do")
    }

    fn make_completed_minion_with_command(
        pr: Option<&str>,
        attempt_count: u32,
        command: &str,
    ) -> MinionInfo {
        use crate::minion_registry::{MinionMode, OrchestrationPhase};
        use std::path::PathBuf;
        MinionInfo {
            repo: "owner/repo".to_string(),
            issue: Some(42),
            command: command.to_string(),
            prompt: "test".to_string(),
            started_at: chrono::Utc::now(),
            branch: "minion/issue-42-M001".to_string(),
            worktree: PathBuf::from("/tmp/test"),
            status: "active".to_string(),
            pr: pr.map(String::from),
            session_id: uuid::Uuid::new_v4().to_string(),
            pid: None,
            pid_start_time: None,
            mode: MinionMode::Stopped,
            last_activity: chrono::Utc::now(),
            orchestration_phase: OrchestrationPhase::Completed,
            token_usage: None,
            agent_name: "claude".to_string(),
            agent_profile: None,
            timeout_deadline: None,
            attempt_count,
            no_watch: false,
            last_review_check_time: None,
            pr_merged: false,
            wake_reason: None,
            quota_paused_until: None,
            quota_targets: Vec::new(),
            archived_at: None,
            pending_review_sha: None,
            session_established: None,
            failed_phase: None,
            run_dir: None,
            managed_checkout: None,
            questions_asked: 0,
            last_question_number: 0,
            answer_pending: false,
            branch_held_back: false,
            failed_answer: None,
            question_comment_id: None,
            input_since_question: false,
            pr_question: None,
            waiting_label_left: false,
            ci_refusal: None,
            stop_survivors: Vec::new(),
            answered_comments: Vec::new(),
            no_questions: false,
        }
    }

    #[test]
    fn test_find_wake_candidates_empty_registry() {
        let minions: Vec<(String, MinionInfo)> = vec![];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(candidates.is_empty(), "Empty registry yields no candidates");
    }

    #[test]
    fn test_find_wake_candidates_skips_minions_without_prs() {
        let info = make_completed_minion(None, 0);
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Minion without a PR must not be a candidate"
        );
    }

    #[test]
    fn test_find_wake_candidates_waits_for_quota_pause() {
        // Keep the real ~/.gru pause files out of it.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let mut info = make_completed_minion(Some("10"), 0);
        info.quota_paused_until = Some(Utc::now() + chrono::Duration::hours(2));
        let minions = vec![("M001".to_string(), info.clone())];
        assert!(find_wake_candidates(&minions, 3).is_empty());

        // After the reset it is woken as usual.
        info.quota_paused_until = Some(Utc::now() - chrono::Duration::minutes(1));
        let minions = vec![("M001".to_string(), info)];
        assert_eq!(find_wake_candidates(&minions, 3), vec!["M001".to_string()]);
    }

    #[test]
    fn test_monitor_quota_exit_on_last_attempt_stays_wakeable() {
        // A wake-up resume on its last allowed attempt whose monitor exits
        // during a pause gives the attempt back, so it can be woken after
        // the reset instead of being stuck at the cap.
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let mut info = make_completed_minion(Some("10"), 2);
        info.record_resume_attempt();
        assert!(find_wake_candidates(&[("M001".to_string(), info.clone())], 3).is_empty());

        info.record_quota_exit(
            Utc::now() - chrono::Duration::minutes(1),
            vec![builtin("claude")],
        );
        let minions = vec![("M001".to_string(), info.clone())];
        assert_eq!(find_wake_candidates(&minions, 3), vec!["M001".to_string()]);
        assert!(quota_wait_over(&info, Utc::now()));
    }

    #[test]
    fn test_quota_wait_over_after_recorded_pause_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        let now = Utc::now();
        let mut info = make_completed_minion(Some("10"), 0);
        assert!(!quota_wait_over(&info, now));
        info.quota_paused_until = Some(now + chrono::Duration::hours(1));
        assert!(!quota_wait_over(&info, now));
        info.quota_paused_until = Some(now - chrono::Duration::minutes(1));
        assert!(quota_wait_over(&info, now));
    }

    #[test]
    fn test_find_wake_candidates_skips_over_max_attempts() {
        let info = make_completed_minion(Some("10"), 3);
        let minions = vec![("M001".to_string(), info)];
        // max_attempts=3 means attempt_count must be < 3; attempt_count=3 is over limit
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Minion at max_attempts must not be a candidate"
        );
    }

    #[test]
    fn test_find_wake_candidates_requires_completed_phase() {
        use crate::minion_registry::OrchestrationPhase;
        let mut info = make_completed_minion(Some("10"), 0);
        // MonitoringPr is an active phase, not Completed — excluded by the == Completed check
        info.orchestration_phase = OrchestrationPhase::MonitoringPr;
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Only Completed-phase minions are candidates; any other phase is excluded"
        );
    }

    #[test]
    fn test_find_wake_candidates_returns_eligible_minion() {
        let info = make_completed_minion(Some("10"), 0);
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert_eq!(candidates, vec!["M001"]);
    }

    #[test]
    fn test_find_wake_candidates_skips_review_minions() {
        let info = make_completed_minion_with_command(Some("10"), 0, "review");
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Review minions are one-shot and must not be wake candidates"
        );
    }

    #[test]
    fn test_find_wake_candidates_skips_prompt_minions() {
        let info = make_completed_minion_with_command(Some("10"), 0, "prompt");
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Prompt minions are one-shot and must not be wake candidates"
        );
    }

    #[test]
    fn test_find_wake_candidates_allows_fix_minions() {
        let info = make_completed_minion_with_command(Some("10"), 0, "fix");
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert_eq!(
            candidates,
            vec!["M001"],
            "Fix minions should be wake candidates"
        );
    }

    #[test]
    fn test_find_wake_candidates_skips_unknown_command() {
        let info = make_completed_minion_with_command(Some("10"), 0, "respond");
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Unknown commands must not be wake candidates until explicitly allowed"
        );
    }

    #[test]
    fn test_find_wake_candidates_skips_no_watch_minions() {
        let mut info = make_completed_minion(Some("10"), 0);
        info.no_watch = true;
        let minions = vec![("M001".to_string(), info)];
        let candidates = find_wake_candidates(&minions, 3);
        assert!(
            candidates.is_empty(),
            "Fire-and-forget (--no-watch) minions must not be wake candidates"
        );
    }

    #[test]
    fn test_find_wake_candidates_skips_pr_merged() {
        let mut info = make_completed_minion(Some("42"), 0);
        info.pr_merged = true;
        assert!(find_wake_candidates(&[("M001".to_string(), info)], 3).is_empty());
    }

    #[test]
    fn test_find_wake_candidates_dedupes_by_repo_and_pr() {
        let mut old = make_completed_minion(Some("42"), 0);
        old.started_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let new = make_completed_minion(Some("42"), 0);
        let mut other_repo = make_completed_minion(Some("42"), 0);
        other_repo.repo = "other/repo".to_string();
        let minions = vec![
            ("M001".to_string(), old),
            ("M002".to_string(), new),
            ("M003".to_string(), other_repo),
        ];
        let c = find_wake_candidates(&minions, 3);
        assert_eq!(c, vec!["M002".to_string(), "M003".to_string()]);
    }

    #[test]
    fn test_find_wake_candidates_newest_ineligible_blocks_older() {
        let mut old = make_completed_minion(Some("42"), 0);
        old.started_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut new = make_completed_minion(Some("42"), 0);
        new.no_watch = true;
        let minions = vec![("M001".to_string(), old), ("M002".to_string(), new)];
        assert!(find_wake_candidates(&minions, 3).is_empty());
    }

    #[test]
    fn test_find_wake_candidates_merged_sibling_blocks_pr() {
        let mut old = make_completed_minion(Some("42"), 0);
        old.started_at = chrono::Utc::now() - chrono::Duration::hours(2);
        old.pr_merged = true;
        let new = make_completed_minion(Some("42"), 0);
        let minions = vec![("M001".to_string(), old), ("M002".to_string(), new)];
        assert!(find_wake_candidates(&minions, 3).is_empty());
    }

    #[test]
    fn test_find_wake_candidates_newer_review_sibling_does_not_displace_owner() {
        let mut owner = make_completed_minion(Some("42"), 0);
        owner.started_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let mut review = make_completed_minion(Some("42"), 0);
        review.command = "review".to_string();
        let minions = vec![("M001".to_string(), owner), ("M002".to_string(), review)];
        assert_eq!(find_wake_candidates(&minions, 3), vec!["M001".to_string()]);

        // A merged flag on the review sibling still suppresses the PR.
        let mut merged_review = make_completed_minion(Some("42"), 0);
        merged_review.command = "review".to_string();
        merged_review.pr_merged = true;
        let owner = make_completed_minion(Some("42"), 0);
        let minions = vec![
            ("M001".to_string(), owner),
            ("M002".to_string(), merged_review),
        ];
        assert!(find_wake_candidates(&minions, 3).is_empty());
    }

    #[test]
    fn test_closed_pr_cooldown_outlasts_default() {
        let now = Utc::now();
        let last = now - chrono::Duration::minutes(30);
        assert!(!within_wake_cooldown(last, now, WAKE_COOLDOWN));
        assert!(within_wake_cooldown(last, now, CLOSED_PR_WAKE_COOLDOWN));
    }

    // --- within_wake_cooldown tests ---

    #[test]
    fn test_within_wake_cooldown_true_when_recently_checked() {
        let now = Utc::now();
        let last_check = now - chrono::Duration::seconds(60); // 1 minute ago
        let cooldown = Duration::from_secs(5 * 60); // 5 minute cooldown
        assert!(
            within_wake_cooldown(last_check, now, cooldown),
            "Should be within cooldown when only 1 minute has elapsed of a 5-minute cooldown"
        );
    }

    #[test]
    fn test_within_wake_cooldown_false_when_cooldown_elapsed() {
        let now = Utc::now();
        let last_check = now - chrono::Duration::seconds(6 * 60); // 6 minutes ago
        let cooldown = Duration::from_secs(5 * 60); // 5 minute cooldown
        assert!(
            !within_wake_cooldown(last_check, now, cooldown),
            "Should not be within cooldown when 6 minutes have elapsed of a 5-minute cooldown"
        );
    }

    #[test]
    fn test_within_wake_cooldown_false_for_epoch_default() {
        // DateTime::UNIX_EPOCH is the default for never-checked minions; cooldown must not block them.
        let now = Utc::now();
        let cooldown = Duration::from_secs(5 * 60);
        assert!(
            !within_wake_cooldown(DateTime::UNIX_EPOCH, now, cooldown),
            "Never-checked minion (epoch default) must pass the cooldown check"
        );
    }

    // --- should_wake_minion tests ---

    #[test]
    fn test_should_wake_minion_false_for_closed_pr() {
        assert!(
            !should_wake_minion(false, 2, false),
            "Closed/merged PR must never trigger wake-up"
        );
    }

    #[test]
    fn test_should_wake_minion_false_for_closed_pr_with_conflict() {
        assert!(
            !should_wake_minion(false, 0, true),
            "Closed/merged PR must never trigger wake-up even with conflict"
        );
    }

    #[test]
    fn test_should_wake_minion_false_for_no_reviews_no_conflict() {
        assert!(
            !should_wake_minion(true, 0, false),
            "Open PR with zero unaddressed reviews and no conflict must not trigger wake-up"
        );
    }

    #[test]
    fn test_should_wake_minion_true_when_reviews_pending() {
        assert!(
            should_wake_minion(true, 1, false),
            "Wake-up must trigger when PR is open and reviews are pending"
        );
    }

    #[test]
    fn test_should_wake_minion_true_when_merge_conflict() {
        assert!(
            should_wake_minion(true, 0, true),
            "Wake-up must trigger when PR is open and has merge conflict"
        );
    }

    #[test]
    fn test_should_wake_minion_true_when_reviews_and_conflict() {
        assert!(
            should_wake_minion(true, 2, true),
            "Wake-up must trigger when PR has both reviews and conflict"
        );
    }

    #[test]
    fn test_retry_hold_until_waits_on_auto_resumed_minions_backend() {
        let until = Utc::now() + chrono::Duration::hours(1);
        let later = until + chrono::Duration::hours(1);
        let pauses = |t: &QuotaTarget| match t.backend.as_str() {
            "antigravity" => Some(until),
            "codex" => Some(later),
            _ => None,
        };
        let fallback = LabAgentChoice::Use("claude");
        // Fresh start with a usable fallback: no hold.
        assert_eq!(retry_hold_until(None, None, &fallback, pauses), None);
        // Fresh start with nothing usable: wait for the choice's pause.
        let paused = LabAgentChoice::Paused {
            target: builtin("antigravity"),
            until,
        };
        assert_eq!(retry_hold_until(None, None, &paused, pauses), Some(until));
        // The Minion that will be auto-resumed is on a paused backend: wait,
        // even though Lab would pass the fallback.
        assert_eq!(
            retry_hold_until(Some(&builtin("antigravity")), None, &fallback, pauses),
            Some(until)
        );
        // Auto-resume on a usable backend: no hold, even if the choice is paused.
        assert_eq!(
            retry_hold_until(Some(&builtin("claude")), None, &paused, pauses),
            None
        );
        // Quota wait whose worktree is gone (fresh start): its old backend
        // has recovered, but the repo's agent is paused with no fallback.
        assert_eq!(
            retry_hold_until(None, Some(&builtin("claude")), &paused, pauses),
            Some(until)
        );
        // ...and with a usable choice, it still waits for the quota backend.
        assert_eq!(
            retry_hold_until(None, Some(&builtin("codex")), &fallback, pauses),
            Some(later)
        );
        // Both set: the later pause wins.
        assert_eq!(
            retry_hold_until(
                Some(&builtin("antigravity")),
                Some(&builtin("codex")),
                &fallback,
                pauses
            ),
            Some(later)
        );
    }

    #[test]
    fn test_resume_target_picks_most_recent_live_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let mut old = make_resumable("M001", "o/r", Some(1)).info;
        old.worktree = tmp.path().to_path_buf();
        old.agent_name = "codex".to_string();
        old.last_activity = Utc::now() - chrono::Duration::hours(2);
        let mut recent = old.clone();
        recent.agent_name = "antigravity".to_string();
        recent.last_activity = Utc::now();
        let mut failed = recent.clone();
        failed.agent_name = "pi".to_string();
        failed.orchestration_phase = OrchestrationPhase::Failed;
        failed.last_activity = Utc::now() + chrono::Duration::minutes(1);
        let mut gone = recent.clone();
        gone.agent_name = "claude".to_string();
        gone.worktree = tmp.path().join("missing");
        gone.last_activity = Utc::now() + chrono::Duration::minutes(2);

        let minions = vec![
            ("M001".to_string(), old),
            ("M002".to_string(), recent),
            ("M003".to_string(), failed),
            ("M004".to_string(), gone),
        ];
        assert_eq!(
            resume_target(minions.clone())
                .map(|i| i.agent_name)
                .as_deref(),
            Some("antigravity")
        );
        let terminal_only: Vec<_> = minions.into_iter().skip(2).collect();
        assert!(resume_target(terminal_only).is_none());
    }

    // --- sort_and_dedup_resumable tests ---

    fn make_resumable(minion_id: &str, repo: &str, issue: Option<u64>) -> ResumableMinion {
        use crate::minion_registry::{MinionInfo, MinionMode, OrchestrationPhase};
        use chrono::Utc;
        use std::path::PathBuf;
        let now = Utc::now();
        ResumableMinion {
            minion_id: minion_id.to_string(),
            info: MinionInfo {
                repo: repo.to_string(),
                issue,
                command: "do".to_string(),
                prompt: String::new(),
                started_at: now,
                branch: format!(
                    "minion/issue-{}-{}",
                    issue.map_or("none".to_string(), |n| n.to_string()),
                    minion_id
                ),
                worktree: PathBuf::from("/tmp/test"),
                status: "active".to_string(),
                pr: None,
                session_id: uuid::Uuid::new_v4().to_string(),
                pid: None,
                pid_start_time: None,
                mode: MinionMode::Stopped,
                last_activity: now,
                orchestration_phase: OrchestrationPhase::RunningAgent,
                token_usage: None,
                agent_name: "claude".to_string(),
                agent_profile: None,
                timeout_deadline: None,
                attempt_count: 0,
                no_watch: false,
                last_review_check_time: None,
                pr_merged: false,
                wake_reason: None,
                quota_paused_until: None,
                quota_targets: Vec::new(),
                archived_at: None,
                pending_review_sha: None,
                session_established: None,
                failed_phase: None,
                run_dir: None,
                managed_checkout: None,
                questions_asked: 0,
                last_question_number: 0,
                answer_pending: false,
                branch_held_back: false,
                failed_answer: None,
                question_comment_id: None,
                input_since_question: false,
                pr_question: None,
                waiting_label_left: false,
                ci_refusal: None,
                stop_survivors: Vec::new(),
                answered_comments: Vec::new(),
                no_questions: false,
            },
        }
    }

    #[test]
    fn test_sort_and_dedup_resumable_picks_most_recent() {
        // Three minions for the same issue; M003 is the most recent and should win.
        let candidates = vec![
            make_resumable("M001", "owner/repo", Some(42)),
            make_resumable("M003", "owner/repo", Some(42)),
            make_resumable("M002", "owner/repo", Some(42)),
        ];
        let result = sort_and_dedup_resumable(candidates);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].minion_id, "M003");
    }

    #[test]
    fn test_sort_and_dedup_resumable_keeps_one_per_issue() {
        // Two issues, two minions each; only the newer one per issue should survive.
        let candidates = vec![
            make_resumable("M001", "owner/repo", Some(10)),
            make_resumable("M004", "owner/repo", Some(10)),
            make_resumable("M002", "owner/repo", Some(20)),
            make_resumable("M003", "owner/repo", Some(20)),
        ];
        let result = sort_and_dedup_resumable(candidates);
        assert_eq!(result.len(), 2);
        let ids: Vec<&str> = result.iter().map(|r| r.minion_id.as_str()).collect();
        assert!(
            ids.contains(&"M004"),
            "issue 10: expected M004, got {:?}",
            ids
        );
        assert!(
            ids.contains(&"M003"),
            "issue 20: expected M003, got {:?}",
            ids
        );
    }

    #[test]
    fn test_sort_and_dedup_resumable_legacy_uppercase_ids() {
        // Legacy IDs used uppercase letters for digits 10-35.
        // M00Z (legacy) and M00a (current) both represent 35; M00a is a current-format
        // ID while M00Z is legacy.  The sort must not incorrectly rank the legacy
        // uppercase ID higher than a current ID with the same numeric value.
        // M010 = 36, which is strictly greater than M00z = 35, so M010 must win.
        let candidates = vec![
            make_resumable("M00Z", "owner/repo", Some(1)), // legacy uppercase, value = 35
            make_resumable("M010", "owner/repo", Some(1)), // current lowercase, value = 36
        ];
        let result = sort_and_dedup_resumable(candidates);
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].minion_id, "M010",
            "M010 (36) must rank higher than M00Z (35)"
        );
    }

    #[test]
    fn test_sort_and_dedup_resumable_empty() {
        let result = sort_and_dedup_resumable(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_sort_and_dedup_resumable_single() {
        let candidates = vec![make_resumable("M001", "owner/repo", Some(42))];
        let result = sort_and_dedup_resumable(candidates);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].minion_id, "M001");
    }

    // --- check_pr_merge_state tests ---

    #[test]
    fn test_check_pr_merge_state_no_pr() {
        let decision = check_pr_merge_state(None, |_| unreachable!());
        assert_eq!(decision, PrResumeDecision::Resume);
    }

    #[test]
    fn test_check_pr_merge_state_pr_still_open() {
        let decision = check_pr_merge_state(Some("42"), |num| {
            assert_eq!(num, 42);
            Ok(true) // PR is open
        });
        assert_eq!(decision, PrResumeDecision::Resume);
    }

    #[test]
    fn test_check_pr_merge_state_pr_merged_or_closed() {
        let decision = check_pr_merge_state(Some("99"), |num| {
            assert_eq!(num, 99);
            Ok(false) // PR is merged/closed
        });
        assert_eq!(decision, PrResumeDecision::SkipCompleted { pr_num: 99 });
    }

    #[test]
    fn test_check_pr_merge_state_transient_error() {
        let decision = check_pr_merge_state(Some("7"), |_| Err(anyhow::anyhow!("network timeout")));
        match decision {
            PrResumeDecision::RetryNextPoll { pr_num, error } => {
                assert_eq!(pr_num, 7);
                assert!(error.contains("network timeout"));
            }
            other => panic!("expected RetryNextPoll, got {:?}", other),
        }
    }

    #[test]
    fn test_check_pr_merge_state_unparseable_pr() {
        let decision = check_pr_merge_state(Some("not-a-number"), |_| unreachable!());
        assert_eq!(decision, PrResumeDecision::Resume);
    }

    /// Verifies that an issue with gru:done should not have gru:todo restored.
    /// This is the core logic behind the reap_children guard: if an issue already
    /// has a terminal label, adding the ready label would cause spurious re-spawns.
    #[test]
    fn test_done_label_prevents_eligibility() {
        use crate::github::{check_issue_eligibility, IssueLabel};

        let labels = vec![
            IssueLabel {
                name: "gru:done".to_string(),
            },
            IssueLabel {
                name: "gru:todo".to_string(),
            },
        ];
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible, "Issue with gru:done should not be eligible");
        assert!(reason.unwrap().contains("gru:done"));
    }

    /// Verifies that gru:failed also prevents label restoration.
    #[test]
    fn test_failed_label_prevents_eligibility() {
        use crate::github::{check_issue_eligibility, IssueLabel};

        let labels = vec![IssueLabel {
            name: "gru:failed".to_string(),
        }];
        let (eligible, reason) = check_issue_eligibility("OPEN", &labels);
        assert!(!eligible, "Issue with gru:failed should not be eligible");
        assert!(reason.unwrap().contains("gru:failed"));
    }

    /// Verifies that an issue without terminal labels IS eligible for
    /// label restoration, confirming the normal early-exit path still works.
    #[test]
    fn test_no_terminal_label_allows_restoration() {
        use crate::github::{check_issue_eligibility, IssueLabel};

        let labels = vec![IssueLabel {
            name: "gru:todo".to_string(),
        }];
        let (eligible, _) = check_issue_eligibility("OPEN", &labels);
        assert!(eligible, "Issue without terminal labels should be eligible");
    }

    /// MonitoringPr minions that die after being resumed should be re-resumed
    /// on the next poll cycle (not blocked by resumed_this_session).
    #[test]
    fn test_monitoring_pr_minion_bypasses_resumed_this_session() {
        use crate::minion_registry::OrchestrationPhase;

        let mut resumed_this_session: HashSet<String> = HashSet::new();
        resumed_this_session.insert("M001".to_string());
        resumed_this_session.insert("M002".to_string());

        // M001 is MonitoringPr — should pass through the filter
        let mut monitoring = make_resumable("M001", "owner/repo", Some(42));
        monitoring.info.orchestration_phase = OrchestrationPhase::MonitoringPr;

        // M002 is RunningAgent — should be blocked by resumed_this_session
        let running = make_resumable("M002", "owner/repo", Some(43));
        assert_eq!(
            running.info.orchestration_phase,
            OrchestrationPhase::RunningAgent
        );

        // M003 is MonitoringPr but NOT in resumed_this_session — should pass
        let mut fresh = make_resumable("M003", "owner/repo", Some(44));
        fresh.info.orchestration_phase = OrchestrationPhase::MonitoringPr;

        let candidates = vec![monitoring, running, fresh];
        let filtered: Vec<_> = candidates
            .into_iter()
            .filter(|c| {
                !is_blocked_by_session_guard(
                    &c.minion_id,
                    &c.info.orchestration_phase,
                    &resumed_this_session,
                )
            })
            .collect();

        let ids: Vec<&str> = filtered.iter().map(|r| r.minion_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["M001", "M003"],
            "MonitoringPr minions must bypass resumed_this_session; RunningAgent must not"
        );
    }

    /// Verifies that resumable minions can carry PR metadata,
    /// which resume_interrupted_minions uses to check merge state.
    #[test]
    fn test_resumable_minion_with_pr_is_deduped_correctly() {
        let mut c1 = make_resumable("M001", "owner/repo", Some(42));
        c1.info.pr = Some("100".to_string());
        let mut c2 = make_resumable("M003", "owner/repo", Some(42));
        c2.info.pr = Some("101".to_string());

        let result = sort_and_dedup_resumable(vec![c1, c2]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].minion_id, "M003");
        // The most recent minion's PR is the one that will be checked
        assert_eq!(result[0].info.pr.as_deref(), Some("101"));
    }

    // --- minion_has_pr_entry tests ---

    fn make_pr_minion(repo: &str, pr: Option<&str>, archived: bool) -> MinionInfo {
        let mut info = make_completed_minion(pr, 0);
        info.repo = repo.to_string();
        if archived {
            info.archived_at = Some(chrono::Utc::now());
        }
        info
    }

    #[test]
    fn test_minion_has_pr_entry_matches() {
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::MonitoringPr;
        info.pid = Some(std::process::id());
        info.pid_start_time = None;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Running entry with matching repo+PR must return true"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_stopped_monitoring_is_not_monitored() {
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::Completed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Stopped Minion that quit monitoring must not block the sweep"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_quota_paused_blocks() {
        // Even an expired pause blocks: the Minion may still be waiting for a
        // Lab slot to continue.
        for offset in [chrono::Duration::hours(1), chrono::Duration::hours(-1)] {
            let mut info = make_pr_minion("owner/repo", Some("42"), false);
            info.quota_paused_until = Some(chrono::Utc::now() + offset);
            let minions = vec![("M001".to_string(), info)];
            assert!(minion_has_pr_entry_with(
                &minions,
                "owner/repo",
                "42",
                |_| false
            ));
        }
    }

    #[tokio::test]
    async fn test_finished_checkout_unpushed_work() {
        let dir = tempfile::tempdir().unwrap();
        // No checkout: nothing pending.
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // Legacy layout: the Minion dir is the checkout. Uncommitted edits count.
        let run = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .status()
                .unwrap();
            assert!(st.success());
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "one"]);
        // No remote-tracking ref, checkpoint or listed head: publication can't
        // be verified, so hold.
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // Gru's own legacy state file doesn't count.
        std::fs::write(dir.path().join(".gru_pr_state.json"), "{}").unwrap();
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // An unpushed commit does.
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        run(&["add", "b.txt"]);
        run(&["commit", "-q", "-m", "two"]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // The remote advancing past an unchanged local branch is not pending
        // work, even with a stale checkpoint (a fetch after someone else's push).
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(&["update-ref", "refs/worktree/gru-synced/main", "HEAD"]);
        run(&["tag", "tip"]);
        std::fs::write(dir.path().join("c.txt"), "c").unwrap();
        run(&["add", "c.txt"]);
        run(&["commit", "-q", "-m", "three"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(&["update-ref", "refs/heads/main", "tip"]);
        run(&["reset", "-q", "--hard", "tip"]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // A rewind behind the checkpoint is.
        run(&["reset", "-q", "--hard", "HEAD~1"]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // A detached HEAD at a published commit is harmless; at a new commit it
        // is pending work.
        run(&["reset", "-q", "--hard", "tip"]);
        run(&["checkout", "-q", "--detach", "origin/main"]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        std::fs::write(dir.path().join("d.txt"), "d").unwrap();
        run(&["add", "d.txt"]);
        run(&["commit", "-q", "-m", "agent"]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // Published only to an unrelated remote branch: still pending.
        run(&["update-ref", "refs/remotes/origin/recovery", "HEAD"]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // A remote that was force-pushed (rebased) past an unchanged,
        // checkpointed local branch is not pending work.
        run(&["checkout", "-q", "main"]);
        run(&["update-ref", "refs/worktree/gru-synced/main", "main"]);
        run(&["checkout", "-q", "--orphan", "rebased"]);
        run(&["commit", "-q", "--allow-empty", "-m", "rebased"]);
        run(&["update-ref", "refs/remotes/origin/main", "rebased"]);
        run(&["checkout", "-q", "main"]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        // A local branch rewound and force-pushed (equal to the remote) isn't
        // pending either.
        run(&["update-ref", "refs/remotes/origin/main", "main"]);
        run(&["update-ref", "refs/worktree/gru-synced/main", "HEAD~1"]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
    }

    #[tokio::test]
    async fn test_finished_checkout_excludes_the_prs_base_branch() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .status()
                .unwrap();
            assert!(st.success());
        };
        run(&["init", "-q", "-b", "feature"]);
        run(&["commit", "-q", "--allow-empty", "-m", "one"]);
        run(&["update-ref", "refs/remotes/origin/feature", "HEAD"]);
        run(&["checkout", "-q", "-b", "rel"]);
        run(&["commit", "-q", "--allow-empty", "-m", "newer base"]);
        run(&["update-ref", "refs/remotes/origin/release", "HEAD"]);
        run(&["checkout", "-q", "--detach", "origin/release"]);
        // The PR targets `release`, whose tip is published: not pending.
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "feature", "release", "").await);
        // Against another base it would look like unpublished work.
        assert!(finished_checkout_has_unpushed_work(dir.path(), "feature", "main", "").await);
    }

    #[tokio::test]
    async fn test_finished_checkout_marker_checkpoint_and_listed_head() {
        // A `checkout/` directory with contents but no `.git` marker is held.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("checkout")).unwrap();
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);
        std::fs::write(dir.path().join("checkout/x.rs"), "x").unwrap();
        assert!(finished_checkout_has_unpushed_work(dir.path(), "main", "main", "").await);

        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q", "-b", "feature"]);
        run(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = run(&["rev-parse", "HEAD"]);
        run(&["update-ref", "refs/worktree/gru-synced/feature", "HEAD"]);
        // No tracking ref, branch equals its checkpoint: nothing pending.
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "feature", "main", "").await);
        // No tracking ref and the branch moved past its checkpoint: pending.
        run(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = run(&["rev-parse", "HEAD"]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "feature", "main", "").await);
        // The listed PR head already has it: published.
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "feature", "main", &two).await);
        // Cached tracking at A, local tip B, listed PR head C (A -> B -> C):
        // every local commit is published.
        run(&["update-ref", "refs/remotes/origin/feature", &one]);
        run(&["commit", "-q", "--allow-empty", "-m", "three"]);
        let three = run(&["rev-parse", "HEAD"]);
        run(&["reset", "-q", "--hard", &two]);
        assert!(!finished_checkout_has_unpushed_work(dir.path(), "feature", "main", &three).await);
        run(&["update-ref", "-d", "refs/remotes/origin/feature"]);
        // `origin/HEAD` pointing somewhere unrelated doesn't excuse a commit.
        run(&["update-ref", "refs/remotes/origin/main", &one]);
        run(&["update-ref", "refs/remotes/origin/other", &two]);
        run(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/other",
        ]);
        run(&["update-ref", "refs/remotes/origin/feature", &one]);
        assert!(finished_checkout_has_unpushed_work(dir.path(), "feature", "main", "").await);
    }

    #[test]
    fn test_minion_has_pr_entry_non_monitoring_command_does_not_block() {
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.command = "review".to_string();
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(!minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |_| false
        ));
    }

    #[test]
    fn test_minion_has_pr_entry_held_lock_blocks() {
        let info = make_pr_minion("owner/repo", Some("42"), false);
        let minions = vec![("M001".to_string(), info)];
        assert!(minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |id| id == "M001"
        ));
        assert!(!minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |_| false
        ));
    }

    #[test]
    fn test_minion_has_pr_entry_setup_phase_blocks() {
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::Setup;
        let minions = vec![("M001".to_string(), info)];
        assert!(minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |_| false
        ));
    }

    #[test]
    fn test_minion_has_pr_entry_active_phase_blocks() {
        for phase in [
            OrchestrationPhase::RunningAgent,
            OrchestrationPhase::CreatingPr,
            OrchestrationPhase::MonitoringPr,
        ] {
            let mut info = make_pr_minion("owner/repo", Some("42"), false);
            info.orchestration_phase = phase;
            let minions = vec![("M001".to_string(), info)];
            assert!(minion_has_pr_entry_with(
                &minions,
                "owner/repo",
                "42",
                |_| false
            ));
        }
    }

    #[test]
    fn test_minion_has_pr_entry_pending_quota_response_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::Completed;
        info.worktree = dir.path().to_path_buf();
        let minions = vec![("M001".to_string(), info.clone())];
        assert!(!minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |_| false
        ));
        let minions = vec![("M001".to_string(), info)];
        for marker in [
            crate::commands::fix::monitor::QUOTA_PENDING_MARKER,
            crate::ci::FOLLOW_UP_MARKER,
        ] {
            let marker = dir.path().join(marker);
            std::fs::write(&marker, "{}").unwrap();
            assert!(minion_has_pr_entry_with(
                &minions,
                "owner/repo",
                "42",
                |_| false
            ));
            std::fs::remove_file(&marker).unwrap();
        }
    }

    #[test]
    fn test_minion_has_pr_entry_any_responsible_entry_blocks() {
        let stopped = make_pr_minion("owner/repo", Some("42"), false);
        let mut failed = make_pr_minion("owner/repo", Some("42"), false);
        failed.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), stopped), ("M002".to_string(), failed)];
        assert!(minion_has_pr_entry_with(
            &minions,
            "owner/repo",
            "42",
            |_| false
        ));
    }

    #[test]
    fn test_minion_has_pr_entry_failed_still_blocks() {
        let mut info = make_pr_minion("owner/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Failed (push refused) Minion must keep blocking the sweep"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_archived_is_excluded() {
        let mut info = make_pr_minion("owner/repo", Some("42"), true);
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Archived entry must not block the sweeper"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_wrong_pr() {
        let mut info = make_pr_minion("owner/repo", Some("99"), false);
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Entry with a different PR number must not match"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_wrong_repo() {
        let mut info = make_pr_minion("other/repo", Some("42"), false);
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Entry for a different repo must not match"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_no_pr_field() {
        let mut info = make_pr_minion("owner/repo", None, false);
        info.orchestration_phase = OrchestrationPhase::Failed;
        let minions = vec![("M001".to_string(), info)];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Entry with no PR field must not match"
        );
    }

    #[test]
    fn test_minion_has_pr_entry_empty_registry() {
        let minions: Vec<(String, MinionInfo)> = vec![];
        assert!(
            !minion_has_pr_entry_with(&minions, "owner/repo", "42", |_| false),
            "Empty registry yields no match"
        );
    }

    // --- RecoveryTracker tests ---

    #[test]
    fn test_recovery_tracker_counts_resets() {
        let mut tracker = RecoveryTracker::new();
        let window = Duration::from_secs(3600);
        assert_eq!(tracker.record_reset("owner/repo", 42, window), 1);
        assert_eq!(tracker.record_reset("owner/repo", 42, window), 2);
        assert_eq!(tracker.record_reset("owner/repo", 42, window), 3);
    }

    #[test]
    fn test_recovery_tracker_counts_independent_per_issue() {
        let mut tracker = RecoveryTracker::new();
        let window = Duration::from_secs(3600);
        tracker.record_reset("owner/repo", 1, window);
        tracker.record_reset("owner/repo", 1, window);
        assert_eq!(tracker.record_reset("owner/repo", 2, window), 1);
    }

    #[test]
    fn test_recovery_tracker_clear_resets_history() {
        let mut tracker = RecoveryTracker::new();
        let window = Duration::from_secs(3600);
        tracker.record_reset("owner/repo", 42, window);
        tracker.record_reset("owner/repo", 42, window);
        tracker.clear("owner/repo", 42);
        assert_eq!(tracker.record_reset("owner/repo", 42, window), 1);
    }

    #[test]
    fn test_recovery_tracker_escalated_flag() {
        let mut tracker = RecoveryTracker::new();
        assert!(!tracker.is_escalated("owner/repo", 42));
        tracker.mark_escalated("owner/repo", 42);
        assert!(tracker.is_escalated("owner/repo", 42));
        tracker.clear("owner/repo", 42);
        assert!(!tracker.is_escalated("owner/repo", 42));
    }

    #[test]
    fn test_recovery_tracker_prunes_old_timestamps() {
        let mut tracker = RecoveryTracker::new();
        // Use a zero-duration window so any existing entry is immediately stale.
        let tiny_window = Duration::from_nanos(0);
        tracker.record_reset("owner/repo", 42, Duration::from_secs(3600));
        // Recording with a zero window prunes the previous entry.
        let count = tracker.record_reset("owner/repo", 42, tiny_window);
        assert_eq!(count, 1, "stale entries should be pruned before counting");
    }

    #[test]
    fn test_recovery_tracker_escalation_threshold() {
        // Simulate the decision logic: escalate when count > max_resets.
        let mut tracker = RecoveryTracker::new();
        let window = Duration::from_secs(3600);
        let max_resets: u32 = 2;

        // First two resets: within limit.
        let c1 = tracker.record_reset("owner/repo", 42, window);
        assert!(c1 <= usize::try_from(max_resets).unwrap());

        let c2 = tracker.record_reset("owner/repo", 42, window);
        assert!(c2 <= usize::try_from(max_resets).unwrap());

        // Third reset: exceeds max_resets → should escalate.
        let c3 = tracker.record_reset("owner/repo", 42, window);
        assert!(c3 > usize::try_from(max_resets).unwrap());
    }

    // --- sweep_policy_allows_merge routing, against a fake `gh` ---
    //
    // Each test re-runs itself in a child process whose PATH holds only a
    // scripted `gh` (so concurrent tests never see it). The child runs the
    // sweep routing; the parent checks which GitHub calls it made.

    /// A failed cancel survives the PR leaving the sweep's listing (ownership
    /// handed from the monitor to the sweeper): each sweep retries it, the
    /// state is retained while it fails, and retired only once GitHub accepts.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_failed_cancel_survives_missing_pr_sweeps_until_it_succeeds() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_failed_cancel_survives_missing_pr_sweeps_until_it_succeeds",
            &[("FAKE_CANCEL", "fail_once")],
        ) {
            // One failed cancel, one successful retry, nothing after.
            assert_eq!(
                crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge"),
                2,
                "{calls:#?}"
            );
            return;
        }
        let key = sweep_judge_key("github.com", "o/r", 7);
        let other = sweep_judge_key("github.com", "o/other", 7);
        let prefix = "github.com/o/r#";
        let mut states: HashMap<String, JudgeState> = HashMap::new();
        // The monitor handed over a state with a failed cancel.
        states
            .entry(key.clone())
            .or_default()
            .note_cancel_result(false);
        states.entry(other.clone()).or_default();
        let listed = HashSet::new(); // PR 7 left the listing

        // Sweep 1: retry fails; the state must be kept.
        reconcile_pending_merges(&mut states).await;
        retain_sweep_judge_states(&mut states, prefix, &listed);
        assert!(states[&key].has_pending_cancel());
        // Other repos' idle state is untouched; it is not this repo's to drop.
        assert!(states.contains_key(&other));

        // Sweep 2: GitHub accepts; the state is retired.
        reconcile_pending_merges(&mut states).await;
        assert!(!states[&key].has_pending_cancel());
        retain_sweep_judge_states(&mut states, prefix, &listed);
        assert!(!states.contains_key(&key));

        // Sweep 3: nothing left to retry (no further gh calls).
        reconcile_pending_merges(&mut states).await;
    }

    #[cfg(unix)]
    fn with_fake_sweep_gh(test: &str, env: &[(&str, &str)]) -> Option<Vec<String>> {
        let mut env = env.to_vec();
        env.push(("FAKE_PR", "7"));
        crate::github::fake_gh::run_in_child(&format!("commands::lab::tests::{test}"), &env)
    }

    /// With auto-merge off, the sweep tries a merge once, then leaves the PR
    /// alone while it stays blocked, even though no judge approved it.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_does_not_retry_a_blocked_merge() {
        let env = [
            ("FAKE_READY", "yes"),
            ("FAKE_FILES", r#"["a.rs",null]"#),
            ("FAKE_AUTO_MERGE", "off"),
            ("FAKE_MERGE_STATE", "BLOCKED"),
        ];
        let test = "test_sweep_does_not_retry_a_blocked_merge";
        if let Some(calls) = with_fake_sweep_gh(test, &env) {
            let count = |needle| crate::github::fake_gh::count(&calls, needle);
            assert_eq!(count("pr list"), 3, "{calls:#?}");
            assert_eq!(count("pr merge 7"), 1, "{calls:#?}");
            // Once to explain the failure, then once per later sweep.
            assert_eq!(count("PrMergeConditions"), 3, "{calls:#?}");
            return;
        }
        let mut config = sweep_test_config(PolicyMode::Enforce);
        config.daemon.repos = vec!["o/r".to_string()];
        let mut states = HashMap::new();
        for _ in 0..3 {
            sweep_orphaned_auto_merge_prs(&config, &mut states).await;
        }
    }

    #[cfg(unix)]
    fn sweep_test_config(mode: PolicyMode) -> LabConfig {
        let mut config = LabConfig::default();
        config.merge.policy_mode = mode;
        // Never resolvable: these paths must not need a judge backend.
        config.agent.default = "no-such-agent".to_string();
        config
    }

    #[cfg(unix)]
    async fn run_sweep_routing(
        mode: PolicyMode,
        state: &mut JudgeState,
    ) -> Option<merge_judge::PendingMerge> {
        let mut repo_policy = None;
        sweep_policy_allows_merge(
            &sweep_test_config(mode),
            "github.com",
            "o",
            "r",
            "7",
            "abc",
            "main",
            &mut repo_policy,
            None,
            state,
        )
        .await
    }

    #[cfg(unix)]
    fn count_calls(calls: &[String], needle: &str) -> usize {
        crate::github::fake_gh::count(calls, needle)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_file_list_failure_cancels_github_merge() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_file_list_failure_cancels_github_merge",
            &[("FAKE_FILES", "fail")],
        ) {
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 1);
            assert_eq!(count_calls(&calls, "--add-label"), 0);
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
        assert!(!state.has_pending_cancel());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_policy_lookup_failure_cancels_and_retries_failed_cancel() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_policy_lookup_failure_cancels_and_retries_failed_cancel",
            &[
                ("FAKE_FILES", r#"["src/main.rs",null]"#),
                ("FAKE_POLICY", "fail"),
                ("FAKE_CANCEL", "fail"),
            ],
        ) {
            // First sweep's cancel fails, then the retry on the next sweep.
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 2);
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
        // The failed cancel is kept, so the sweeper retains the state and
        // retries it on the next sweep (and if the PR leaves the listing).
        assert!(state.has_pending_cancel());
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
        assert!(state.has_pending_cancel());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_protected_change_escalates_once_without_backend() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_protected_change_escalates_once_without_backend",
            &[("FAKE_FILES", r#"[".github/MERGE_POLICY.md",null]"#)],
        ) {
            // Escalated on the first sweep only: cancel, label, comment.
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 1);
            assert_eq!(count_calls(&calls, "--add-label gru:needs-human-review"), 1);
            assert_eq!(count_calls(&calls, "pr comment 7"), 1);
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
        assert!(state.protected_escalated_for("abc", "main"));
        assert!(state.label_was_applied());
        assert!(!state.has_pending_escalation());
        // A later sweep at the same head leaves the PR (and any merge a
        // human requested on it) alone.
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_observe_mode_takes_no_merge_actions() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_observe_mode_takes_no_merge_actions",
            &[("FAKE_FILES", r#"[".github/MERGE_POLICY.md",null]"#)],
        ) {
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 0);
            assert_eq!(count_calls(&calls, "dequeuePullRequest"), 0);
            assert_eq!(count_calls(&calls, "--add-label"), 0);
            assert_eq!(count_calls(&calls, "pulls/7/merge"), 0);
            assert_eq!(count_calls(&calls, "pr merge"), 0);
            // It reports the verdict, once per head.
            assert_eq!(count_calls(&calls, "(observe mode)"), 1, "{calls:#?}");
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Observe, &mut state)
            .await
            .is_none());
        assert!(run_sweep_routing(PolicyMode::Observe, &mut state)
            .await
            .is_none());
        assert!(!state.label_was_applied());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_observe_mode_file_list_failure_does_not_cancel() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_observe_mode_file_list_failure_does_not_cancel",
            &[("FAKE_FILES", "fail")],
        ) {
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 0);
            assert_eq!(count_calls(&calls, "autoMergeRequest"), 0);
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Observe, &mut state)
            .await
            .is_none());
        assert!(!state.has_pending_cancel());
    }

    /// A PR that needs no judge still waits for a requested review.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_without_policy_waits_for_pending_review() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_without_policy_waits_for_pending_review",
            &[
                ("FAKE_FILES", r#"["src/main.rs",null]"#),
                (
                    "FAKE_REVIEW_REQUESTS",
                    r#"{"requestedReviewer":{"login":"alice"}}"#,
                ),
            ],
        ) {
            assert_eq!(count_calls(&calls, "PrPendingReviews"), 1);
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 0);
            return;
        }
        let mut state = JudgeState::default();
        assert!(run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .is_none());
        assert!(!state.has_pending_merge());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sweep_without_policy_merges_via_auto_merge() {
        if let Some(calls) = with_fake_sweep_gh(
            "test_sweep_without_policy_merges_via_auto_merge",
            &[("FAKE_FILES", r#"["src/main.rs",null]"#)],
        ) {
            // No policy, no policy-file change: nothing cancelled or labeled.
            assert_eq!(count_calls(&calls, "disablePullRequestAutoMerge"), 0);
            assert_eq!(count_calls(&calls, "--add-label"), 0);
            return;
        }
        let mut state = JudgeState::default();
        let pending = run_sweep_routing(PolicyMode::Enforce, &mut state)
            .await
            .expect("merge allowed");
        assert_eq!(pending.head_sha, "abc");
        assert_eq!(pending.base_ref, "main");
        assert!(!pending.direct);
    }
}
