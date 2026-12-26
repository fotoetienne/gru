use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::agent::{AgentBackend, TokenUsage};
use crate::agent_quota::QuotaTarget;
use crate::agent_runner::SpawnCallback;
use crate::file_lock::lock_with_timeout;
use crate::github::{
    infer_github_host, is_issue_closed_via_cli, is_pr_merged_via_cli, is_pr_open_via_cli,
};
use crate::workspace::Workspace;

/// Async helper that loads the registry inside `spawn_blocking`, runs the
/// provided closure, and flattens the `JoinError` / inner `Result`.
///
/// This encapsulates the common pattern of:
/// ```ignore
/// tokio::task::spawn_blocking(move || {
///     let mut registry = MinionRegistry::load(None)?;
///     registry.register/update/remove(...)
/// })
/// .await
/// .context("...")??;
/// ```
///
/// The double `??` (JoinError then inner Result) is a subtle footgun that
/// this helper eliminates.
pub(crate) async fn with_registry<F, R>(f: F) -> Result<R>
where
    F: FnOnce(&mut MinionRegistry) -> Result<R> + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut registry = MinionRegistry::load(None)?;
        f(&mut registry)
    })
    .await
    .context("Registry task panicked")?
}

/// Reverts a minion's registry entry to Stopped mode (best-effort).
///
/// Used when a command has claimed a session (e.g. as Interactive or Autonomous)
/// but cannot proceed (spawn failure, bad session ID, unsupported backend, etc.).
/// Errors are silently ignored since this is a cleanup path.
pub(crate) async fn revert_to_stopped(minion_id: &str) {
    let mid = minion_id.to_string();
    let _ = with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.mode = MinionMode::Stopped;
            info.clear_pid();
            info.last_activity = Utc::now();
        })
    })
    .await;
}

/// Atomically mark a minion as failed: clear the process claim and set the
/// orchestration phase to [`OrchestrationPhase::Failed`] in a single registry write.
pub(crate) async fn mark_minion_failed(minion_id: &str) {
    let _ = try_mark_minion_failed(minion_id).await;
}

/// Like [`mark_minion_failed`] but reports registry errors to the caller.
pub(crate) async fn try_mark_minion_failed(minion_id: &str) -> Result<()> {
    let mid = minion_id.to_string();
    with_registry(move |reg| {
        reg.update(&mid, |info| {
            info.mode = MinionMode::Stopped;
            info.clear_pid();
            info.set_phase(OrchestrationPhase::Failed);
            info.last_activity = Utc::now();
        })
    })
    .await
}

/// Retires a Minion whose checkout is unusable: marks it Failed, but only if it
/// is still non-terminal at write time (Lab can mark it Completed without the
/// Minion lock, and that result must not be overwritten). An entry that is
/// already gone counts as retired; real registry I/O errors propagate.
pub(crate) async fn retire_unusable_minion(minion_id: &str) -> Result<()> {
    let mid = minion_id.to_string();
    with_registry(
        move |reg| match reg.get(&mid).map(|i| i.orchestration_phase.is_terminal()) {
            None | Some(true) => Ok(()),
            Some(false) => reg.update(&mid, |info| {
                info.mode = MinionMode::Stopped;
                info.clear_pid();
                info.set_phase(OrchestrationPhase::Failed);
                info.last_activity = Utc::now();
            }),
        },
    )
    .await
}

/// Prune stale registry entries where worktrees no longer exist.
///
/// Uses a three-phase approach so the registry lock is not held during async
/// GitHub API calls:
///
/// 1. **Phase 1 (sync):** Collect candidate entries where `worktree.exists()` is
///    false. Entries without a PR are immediately prunable. Entries with a PR are
///    held for async verification.
/// 2. **Phase 2 (async):** For each candidate that has an associated PR, check
///    whether the PR is still open on GitHub. Only entries whose PR is *not* open
///    (merged, closed, or not found) are added to the final prune list.
/// 3. **Phase 3 (sync):** Re-acquire the registry lock and remove confirmed stale
///    entries.
///
/// Returns the number of entries pruned.
pub(crate) async fn prune_stale_entries() -> Result<usize> {
    // Phase 1: Collect candidates (sync, lock held briefly)
    // Tuple: (minion_id, pr, repo, issue_number)
    let candidates: Vec<(String, Option<String>, String, Option<u64>)> =
        with_registry(|registry| {
            let minions = registry.list();
            let candidates = minions
                .iter()
                .filter(|(_id, info)| !info.worktree.exists())
                .map(|(id, info)| (id.clone(), info.pr.clone(), info.repo.clone(), info.issue))
                .collect();
            Ok(candidates)
        })
        .await?;

    if candidates.is_empty() {
        return Ok(0);
    }

    // Phase 2: Check PR status for candidates that have an open PR (async, no lock).
    // Checks run concurrently via JoinSet to avoid sequential gh CLI hangs.
    let mut to_remove = Vec::new();
    let mut pr_checks = tokio::task::JoinSet::new();

    for (id, pr, repo, issue) in &candidates {
        match pr {
            None => {
                if issue.is_none() {
                    // No issue from ad-hoc `gru prompt` minions — log explicitly before pruning
                    log::info!("Minion {} has no issue (ad-hoc), pruning stale entry", id);
                }
                // No PR associated — safe to prune
                to_remove.push(id.clone());
            }
            Some(pr_number_str) => {
                let pr_number: u64 = match pr_number_str.parse() {
                    Ok(n) => n,
                    Err(_) => {
                        // Malformed PR number — prune the entry
                        log::warn!(
                            "Minion {} has malformed PR number '{}', pruning",
                            id,
                            pr_number_str
                        );
                        to_remove.push(id.clone());
                        continue;
                    }
                };
                // Parse owner/repo
                let parts: Vec<&str> = repo.splitn(2, '/').collect();
                if parts.len() != 2 {
                    log::warn!("Minion {} has malformed repo '{}', pruning", id, repo);
                    to_remove.push(id.clone());
                    continue;
                }
                let (owner, repo_name) = (parts[0], parts[1]);
                let host = infer_github_host(owner, None);

                // Spawn concurrent PR check
                let id = id.clone();
                let owner = owner.to_string();
                let repo_name = repo_name.to_string();
                pr_checks.spawn(async move {
                    let result = is_pr_open_via_cli(&owner, &repo_name, &host, pr_number).await;
                    (id, pr_number, result)
                });
            }
        }
    }

    // Collect all concurrent PR check results
    while let Some(join_result) = pr_checks.join_next().await {
        let (id, pr_number, result) = join_result.context("PR check task panicked")?;
        match result {
            Ok(true) => {
                // PR is still open — do NOT prune
                log::info!(
                    "Minion {} has open PR #{}, keeping registry entry",
                    id,
                    pr_number
                );
            }
            Ok(false) => {
                // PR is merged or closed — safe to prune
                to_remove.push(id);
            }
            Err(e) => {
                // API error — be conservative, don't prune
                log::warn!(
                    "Failed to check PR #{} status for Minion {}: {}. Keeping entry.",
                    pr_number,
                    id,
                    e
                );
            }
        }
    }

    if to_remove.is_empty() {
        return Ok(0);
    }

    // Phase 3: Remove confirmed stale entries (sync, lock held briefly)
    // Re-verify that worktrees still don't exist — a concurrent `gru do` or
    // `gru lab` could have recreated a worktree between phase 1 and now.
    let count = with_registry(move |registry| {
        let still_stale: Vec<String> = to_remove
            .into_iter()
            .filter(|id| !registry.get(id).is_some_and(|info| info.worktree.exists()))
            .collect();
        registry.remove_batch(&still_stale)
    })
    .await?;

    if count > 0 {
        log::info!("🗑️  Pruned {} stale Minion(s) from registry", count);
    }

    Ok(count)
}

/// Auto-archive stopped minions whose PR is merged or issue is closed.
///
/// Uses the same three-phase approach as [`prune_stale_entries`] to minimize
/// lock hold time:
///
/// 1. **Phase 1 (sync):** Collect stopped, non-archived minions as candidates.
/// 2. **Phase 2 (async):** Check GitHub for PR merged / issue closed state.
/// 3. **Phase 3 (sync):** Stamp `archived_at` on confirmed candidates.
///
/// One-time idempotent sweep that clears `pid`/`pid_start_time` on archived
/// entries.
///
/// Pre-#857 versions of lab stamped live PIDs onto archived entries, which made
/// `is_running()` return true and triggered an infinite respawn loop via the
/// duplicate-detection path. The on-disk symptom is an archived entry with a
/// non-null `pid` and `pid_start_time`. This sweep nulls those fields so a
/// freshly-upgraded binary recovers without manual jq surgery.
///
/// Safe to call repeatedly: archived entries that already have null PIDs are
/// untouched and the registry is only written when at least one entry changes.
///
/// Returns the number of entries fixed.
///
/// # Errors
///
/// Returns an error if the registry cannot be saved to disk.
pub async fn clear_pids_on_archived_entries() -> Result<usize> {
    with_registry(|registry| {
        let count = clear_pids_on_archived_entries_impl(registry);
        if count > 0 {
            log::info!(
                "Clearing stale pid/pid_start_time on {} archived registry entries \
                 (issue #857 fixup)",
                count
            );
            registry
                .save()
                .context("Failed to save registry after clearing archived PIDs")?;
        }
        Ok(count)
    })
    .await
}

/// Mutation-only core of [`clear_pids_on_archived_entries`]. Returns the number
/// of entries whose `pid`/`pid_start_time` were nulled. Shared with tests so
/// the assertion path exercises the real filter.
fn clear_pids_on_archived_entries_impl(registry: &mut MinionRegistry) -> usize {
    let mut count = 0usize;
    for info in registry.data.minions.values_mut() {
        if info.archived_at.is_some() && (info.pid.is_some() || info.pid_start_time.is_some()) {
            info.pid = None;
            info.pid_start_time = None;
            count += 1;
        }
    }
    count
}

/// Returns the number of entries archived.
pub async fn auto_archive_completed_minions() -> Result<usize> {
    // Phase 1: Collect candidates (sync, lock held briefly)
    let candidates: Vec<(String, Option<String>, String, Option<u64>)> =
        with_registry(|registry| {
            let minions = registry.list();
            let candidates = minions
                .iter()
                .filter(|(_id, info)| {
                    info.mode == MinionMode::Stopped && info.archived_at.is_none()
                })
                .map(|(id, info)| (id.clone(), info.pr.clone(), info.repo.clone(), info.issue))
                .collect();
            Ok(candidates)
        })
        .await?;

    if candidates.is_empty() {
        return Ok(0);
    }

    // Phase 2: Check GitHub status (async, no lock)
    let mut to_archive = Vec::new();
    for (id, pr, repo, issue) in &candidates {
        let parts: Vec<&str> = repo.splitn(2, '/').collect();
        if parts.len() != 2 {
            log::warn!(
                "Minion {} has malformed repo '{}', skipping archive check",
                id,
                repo
            );
            continue;
        }
        let (owner, repo_name) = (parts[0], parts[1]);
        let host = infer_github_host(owner, None);

        let should_archive = match pr {
            Some(pr_number_str) => {
                // Minion has a PR: check if merged
                let pr_number: u64 = match pr_number_str.parse() {
                    Ok(n) => n,
                    Err(_) => {
                        log::warn!(
                            "Minion {} has malformed PR number '{}', skipping",
                            id,
                            pr_number_str
                        );
                        continue;
                    }
                };
                match is_pr_merged_via_cli(owner, repo_name, &host, pr_number).await {
                    Ok(merged) => merged,
                    Err(e) => {
                        log::warn!(
                            "Failed to check PR #{} merge status for Minion {}: {}",
                            pr_number,
                            id,
                            e
                        );
                        false
                    }
                }
            }
            None => {
                // No PR: check if issue is closed
                match issue {
                    Some(issue_num) => {
                        match is_issue_closed_via_cli(owner, repo_name, &host, *issue_num).await {
                            Ok(closed) => closed,
                            Err(e) => {
                                log::warn!(
                                    "Failed to check issue #{} status for Minion {}: {}",
                                    issue_num,
                                    id,
                                    e
                                );
                                false
                            }
                        }
                    }
                    None => {
                        // No PR and no issue — nothing to check, skip
                        false
                    }
                }
            }
        };

        if should_archive {
            to_archive.push(id.clone());
        }
    }

    if to_archive.is_empty() {
        return Ok(0);
    }

    // Phase 3: Stamp archived_at on confirmed entries (sync, lock held briefly).
    // Uses archive_batch for a single disk write regardless of how many entries are archived.
    let now = Utc::now();
    let count = with_registry(move |registry| registry.archive_batch(&to_archive, now)).await?;

    if count > 0 {
        log::info!("📦 Auto-archived {} completed Minion(s)", count);
    }

    Ok(count)
}

/// Data collected in Phase 1 for a TTL archive candidate.
struct TtlArchiveCandidate {
    id: String,
    repo: String,
    issue: Option<u64>,
    last_activity: DateTime<Utc>,
    quota_paused_until: Option<DateTime<Utc>>,
    /// Waiting for an answer to a question: never archived by TTL, since an
    /// archived Minion isn't found when its issue is picked up again.
    waiting: bool,
}

/// Records on each paused Minion any extension of its agent's shared
/// pause, so the extended deadline is kept after the Minion's own recorded
/// reset passes (when [`MinionInfo::quota_pause_end`] stops merging in the
/// shared pause). Runs on every archive scan, i.e. each Lab poll.
fn persist_quota_extensions(registry: &mut MinionRegistry) -> Result<()> {
    let extended: Vec<(String, DateTime<Utc>)> = registry
        .list()
        .into_iter()
        .filter_map(|(id, info)| {
            let recorded = info.quota_paused_until?;
            let end = info.quota_pause_end()?;
            (end > recorded).then_some((id, end))
        })
        .collect();
    // One write for all of them: each `update` would rewrite the whole
    // registry while holding its lock.
    registry.extend_quota_pauses(&extended)?;
    Ok(())
}

/// Whether a stopped Minion has been idle past the archive TTL.
///
/// A quota-paused Minion is waiting, not abandoned: its TTL clock starts at
/// the pause's end (including a peer's extension of the shared backend pause,
/// see [`MinionInfo::quota_pause_end`]), so multi-day pauses don't archive it
/// before it resumes.
fn ttl_expired(
    last_activity: DateTime<Utc>,
    quota_paused_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> bool {
    let idle_since = quota_paused_until.map_or(last_activity, |until| until.max(last_activity));
    now.signed_duration_since(idle_since) >= ttl
}

/// Auto-archive stopped Minions once there is no remaining actionable signal on GitHub.
///
/// This is a fallback for Minions not covered by [`auto_archive_completed_minions`]:
/// prompt-mode Minions (no issue, no PR), failed `gru do` runs (no PR created),
/// and Minions on ephemeral branches.
///
/// Uses the same three-phase approach as [`prune_stale_entries`]:
///
/// 1. **Phase 1 (sync):** Collect stopped, non-archived Minions with no PR.
/// 2. **Phase 2 (async):** For candidates with an associated issue, check if the
///    issue is closed — if so, mark it for immediate archiving (issue-closed fast
///    path). Otherwise, apply the TTL-based fallback using `last_activity`.
/// 3. **Phase 3 (sync):** Re-acquire lock and stamp `archived_at` on qualifying
///    entries, whether selected via the issue-closed fast path or via TTL.
///
/// Returns the number of Minions archived.
pub async fn auto_archive_stopped_minions(ttl_hours: u64) -> Result<usize> {
    // TTL=0 disables archiving entirely
    if ttl_hours == 0 {
        return Ok(0);
    }
    // Clamp to avoid overflow when casting u64 → i64 for chrono::Duration
    let clamped = ttl_hours.min(i64::MAX as u64);
    let ttl = chrono::Duration::hours(clamped as i64);

    // Phase 1: Collect candidates — stopped, non-archived, no PR (sync, lock held briefly)
    let candidates: Vec<TtlArchiveCandidate> = with_registry(|registry| {
        persist_quota_extensions(registry)?;
        let minions = registry.list();
        let candidates = minions
            .iter()
            .filter(|(_id, info)| {
                info.mode == MinionMode::Stopped && info.archived_at.is_none() && info.pr.is_none()
            })
            .map(|(id, info)| TtlArchiveCandidate {
                id: id.clone(),
                repo: info.repo.clone(),
                issue: info.issue,
                last_activity: info.last_activity,
                quota_paused_until: info.quota_pause_end(),
                waiting: info.orchestration_phase == OrchestrationPhase::Waiting,
            })
            .collect();
        Ok(candidates)
    })
    .await?;

    if candidates.is_empty() {
        return Ok(0);
    }

    // Phase 2: Determine which candidates should be archived (async, no lock)
    let now = Utc::now();
    // (id, selected by TTL rather than the issue-closed fast path)
    let mut to_archive: Vec<(String, bool)> = Vec::new();
    for candidate in &candidates {
        // For candidates with an issue, check if the issue is closed
        if let Some(issue_num) = candidate.issue {
            let parts: Vec<&str> = candidate.repo.splitn(2, '/').collect();
            if parts.len() == 2 {
                let (owner, repo_name) = (parts[0], parts[1]);
                let host = infer_github_host(owner, None);
                match is_issue_closed_via_cli(owner, repo_name, &host, issue_num).await {
                    Ok(true) => {
                        // Issue is closed — archive immediately (definitive signal)
                        to_archive.push((candidate.id.clone(), false));
                        continue;
                    }
                    Ok(false) => {
                        // Issue still open — fall through to TTL check
                    }
                    Err(e) => {
                        // API error — be conservative, fall through to TTL check
                        log::warn!(
                            "Failed to check issue #{} status for {}: {}",
                            issue_num,
                            candidate.id,
                            e
                        );
                    }
                }
            } else {
                log::warn!(
                    "Minion {} has malformed repo '{}', skipping issue check",
                    candidate.id,
                    candidate.repo
                );
            }
        }

        // TTL check: archive if stopped longer than the configured TTL
        if !candidate.waiting
            && ttl_expired(
                candidate.last_activity,
                candidate.quota_paused_until,
                now,
                ttl,
            )
        {
            to_archive.push((candidate.id.clone(), true));
        }
    }

    if to_archive.is_empty() {
        return Ok(0);
    }

    // Phase 3: Stamp archived_at on qualifying entries (sync, lock held briefly).
    // Re-filter: a minion may have gained a PR, or resumed or been paused
    // for quota (moving its TTL clock), between Phase 1 and now.
    let archive_now = Utc::now();
    let count = with_registry(move |registry| {
        let still_eligible: Vec<String> = to_archive
            .into_iter()
            .filter(|(id, by_ttl)| {
                registry.get(id).is_some_and(|info| {
                    info.pr.is_none()
                        && (!by_ttl
                            || (info.orchestration_phase != OrchestrationPhase::Waiting
                                && ttl_expired(
                                    info.last_activity,
                                    info.quota_pause_end(),
                                    archive_now,
                                    ttl,
                                )))
                })
            })
            .map(|(id, _)| id)
            .collect();
        registry.archive_batch(&still_eligible, archive_now)
    })
    .await?;

    if count > 0 {
        log::info!("📦 Auto-archived {} stopped Minion(s) (TTL)", count);
    }

    Ok(count)
}

/// The execution mode of a Minion session
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MinionMode {
    /// Autonomous operation via `gru do` or `gru resume` - stream monitoring
    Autonomous,
    /// Interactive operation via `gru attach` - user in terminal
    Interactive,
    /// Process not running (pid is None)
    #[default]
    Stopped,
}

impl std::fmt::Display for MinionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MinionMode::Autonomous => write!(f, "autonomous"),
            MinionMode::Interactive => write!(f, "interactive"),
            MinionMode::Stopped => write!(f, "stopped"),
        }
    }
}

/// Tracks which phase of the fix orchestration a Minion has reached.
/// Used to resume interrupted sessions from the correct phase.
///
/// Variant order matters: derives `PartialOrd`/`Ord` so earlier phases compare
/// less than later ones (e.g., `Setup < RunningAgent < CreatingPr`).
/// Note: `running_claude` is accepted as a legacy alias for `running_agent`.
/// `Failed` sorts last since it is a terminal state. `Waiting` sorts before
/// `RunningAgent` because the agent has more to do once it is resumed.
///
/// **Important:** resuming relies on the derived `Ord`: `start_phase >
/// RunningAgent` detects phases past the agent session, so reordering variants
/// will silently break that logic. `Failed` says nothing about how far a Minion
/// got; map it through `effective_start_phase` (which uses
/// [`MinionInfo::failed_phase`]) before comparing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OrchestrationPhase {
    /// Initial state - worktree setup in progress or not started
    #[default]
    Setup,
    /// The agent asked a question and exited; it continues its session when
    /// the Minion is resumed. Not active, so the Lab doesn't resume it.
    Waiting,
    /// Worktree created, agent session running
    #[serde(alias = "running_claude")]
    RunningAgent,
    /// Agent completed, PR creation in progress
    CreatingPr,
    /// PR created, monitoring lifecycle (reviews, CI)
    MonitoringPr,
    /// All phases completed successfully
    Completed,
    /// Task failed
    Failed,
}

impl OrchestrationPhase {
    /// Returns true if this phase represents an active (in-progress) state
    /// that can be resumed after interruption.
    pub(crate) fn is_active(&self) -> bool {
        matches!(
            self,
            OrchestrationPhase::RunningAgent
                | OrchestrationPhase::CreatingPr
                | OrchestrationPhase::MonitoringPr
        )
    }

    /// Returns true if this phase is a terminal state (Completed or Failed).
    /// Minions in terminal states do not block new attempts for the same issue.
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self,
            OrchestrationPhase::Completed | OrchestrationPhase::Failed
        )
    }
}

/// Most questions one Minion may ask, on its issue and its PR together.
pub(crate) const MAX_QUESTIONS: u32 = 3;

/// A question a Minion asked on its PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PrQuestion {
    /// The number in the comment's marker.
    pub(crate) n: u32,
    pub(crate) text: String,
    /// `None` if GitHub's reply to posting it didn't say.
    #[serde(default)]
    pub(crate) comment_id: Option<u64>,
    /// Comment ID of the newest reply the agent failed to deal with, or of the
    /// question itself if it failed without an answer. The next try needs a
    /// newer reply.
    #[serde(default)]
    pub(crate) failed_answer: Option<u64>,
    /// Just before it was posted, so older comments needn't be fetched.
    /// The time without an answer counts from here.
    #[serde(default)]
    pub(crate) asked_at: Option<DateTime<Utc>>,
    /// Someone talked to the agent with `gru attach` since. That may have been
    /// the answer, so the question doesn't time out.
    #[serde(default)]
    pub(crate) other_input: bool,
}

/// CI jobs that GitHub refused to start over billing, and what Gru did about it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct CiRefusal {
    /// Name of a check that was refused.
    pub(crate) check: String,
    /// GitHub's reason.
    pub(crate) message: String,
    /// The PR has the comment about it.
    #[serde(default)]
    pub(crate) commented: bool,
    /// The PR and the issue were labelled `gru:blocked`.
    #[serde(default)]
    pub(crate) labelled: bool,
    /// How many CI fix runs the agent had before, which still count afterwards.
    #[serde(default)]
    pub(crate) fix_runs: u32,
    /// The Lab saw that the checks have run and really failed, so the Minion has
    /// something to fix.
    #[serde(default)]
    pub(crate) failed: bool,
}

/// Generates a default session ID for backwards compatibility
fn default_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Generates a default last_activity timestamp for backwards compatibility
fn default_last_activity() -> DateTime<Utc> {
    Utc::now()
}

/// Metadata about a Minion tracked by the Lab
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MinionInfo {
    /// Repository the Minion is working on (e.g., "fotoetienne/gru")
    pub(crate) repo: String,
    /// Issue number the Minion is addressing (None for ad-hoc prompts or PRs without linked issues)
    #[serde(default, deserialize_with = "deserialize_issue")]
    pub(crate) issue: Option<u64>,
    /// Command that started the Minion (e.g., "do", "review", "respond", "rebase").
    /// See [`is_pr_monitoring_command`] — only "do"/"fix" have a PR monitoring
    /// lifecycle; other commands skip post-agent orchestration on resume.
    pub(crate) command: String,
    /// The prompt that was given to the Minion
    pub(crate) prompt: String,
    /// When the Minion was started (ISO 8601 timestamp)
    pub(crate) started_at: DateTime<Utc>,
    /// Git branch the Minion is working on
    pub(crate) branch: String,
    /// Worktree path where the Minion is working
    pub(crate) worktree: PathBuf,
    /// Current status (e.g., "active", "idle")
    pub(crate) status: String,
    /// PR number associated with this Minion (if any)
    pub(crate) pr: Option<String>,

    // Session lifecycle fields
    /// Claude Code session UUID for resume/attach operations
    #[serde(default = "default_session_id")]
    pub(crate) session_id: String,
    /// Process ID of the Claude Code process (None when not running)
    #[serde(default)]
    pub(crate) pid: Option<u32>,
    /// Process start time (seconds since epoch) recorded at spawn.
    /// Used to detect PID reuse: if the OS-reported start time for the PID
    /// differs from this value, the PID was recycled to a different process.
    #[serde(default)]
    pub(crate) pid_start_time: Option<i64>,
    /// Current execution mode of the Minion
    #[serde(default)]
    pub(crate) mode: MinionMode,
    /// Timestamp of the last observed activity (for stuck detection)
    #[serde(default = "default_last_activity")]
    pub(crate) last_activity: DateTime<Utc>,
    /// Which orchestration phase this minion has reached (for resume after interruption)
    #[serde(default)]
    pub(crate) orchestration_phase: OrchestrationPhase,
    /// The phase the minion was in when it was marked `Failed`, so a resume can
    /// continue from there. `None` unless `Failed`, and for entries that failed
    /// before this was recorded. Maintained by [`MinionInfo::set_phase`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed_phase: Option<OrchestrationPhase>,
    /// Accumulated token usage for this minion's session
    #[serde(default)]
    pub(crate) token_usage: Option<TokenUsage>,
    /// Canonical name of the agent backend used by this minion (one of
    /// `AVAILABLE_AGENTS`, e.g. "claude", "codex") — never a profile name
    /// (that goes in `agent_profile`).
    #[serde(default = "default_agent_name")]
    pub(crate) agent_name: String,
    /// Named `[agent.profiles.<name>]` preset this minion was started with,
    /// if any. Resume/attach re-resolve this profile (falling back to
    /// `agent_name` if it was deleted or repointed to another backend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent_profile: Option<String>,
    /// Absolute deadline after which the minion should be timed out
    #[serde(default)]
    pub(crate) timeout_deadline: Option<DateTime<Utc>>,
    /// Number of attempts made for this minion (for retry tracking)
    #[serde(default)]
    pub(crate) attempt_count: u32,
    /// Whether to skip watching (PR monitoring) after agent completes
    #[serde(default)]
    pub(crate) no_watch: bool,
    /// Timestamp of the last review check, used as baseline for detecting new reviews.
    /// Set before self-review, after addressing review feedback, and on monitor exit.
    /// Fallback: if None (e.g., old registry entries), callers should fall back to started_at.
    #[serde(default)]
    pub(crate) last_review_check_time: Option<DateTime<Utc>>,
    /// True once the lab wake-up scan has observed this entry's PR as merged.
    /// Merged PRs are never polled again (persisted across `gru lab` restarts).
    #[serde(default)]
    pub(crate) pr_merged: bool,
    /// Set by the lab daemon when waking a Completed minion due to new reviews
    /// (e.g., "Address review comments on PR #42"). Cleared by the resume path after it is read.
    ///
    /// This drives prompt selection in the resume path: if set, the resume path uses this
    /// review-focused string instead of the generic continuation prompt. However, when
    /// `orchestration_phase == MonitoringPr` (the lab-wake case), `run_autonomous_agent` is
    /// skipped entirely and the prompt is never forwarded to Claude — review handling is done
    /// organically by `monitor_pr_lifecycle` via `last_review_check_time`. The field is still
    /// useful as an observability signal (visible in `gru status` and the registry JSON) and
    /// would take effect for any non-MonitoringPr resume that happens to have wake_reason set.
    #[serde(default)]
    pub(crate) wake_reason: Option<String>,
    /// Set when the Minion's agent stopped because its usage quota is
    /// exhausted: the time the quota resets (or the default pause end). The
    /// Minion stays resumable rather than `Failed`. Cleared when its agent
    /// next starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) quota_paused_until: Option<DateTime<Utc>>,
    /// The agents whose shared pauses this Minion waits for (see
    /// [`MinionInfo::quota_pause_end`]): its own, the merge judge's, or both.
    /// Only meaningful with `quota_paused_until`; empty in entries paused by
    /// older versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) quota_targets: Vec<QuotaTarget>,
    /// Timestamp when this minion was auto-archived (PR merged, issue closed, or TTL expired).
    /// Archived minions are hidden from `gru status` by default; use `--all` to show them.
    #[serde(default)]
    pub(crate) archived_at: Option<DateTime<Utc>>,
    /// Commit SHA for which a self-review was spawned but may not have posted yet.
    ///
    /// Set immediately before calling `trigger_pr_review` so that if the monitoring
    /// session crashes while the review subprocess is still running, a resumed session
    /// can detect that a review was already triggered for this SHA and skip spawning
    /// a duplicate.  Cleared after `trigger_pr_review` returns (success or error).
    #[serde(default)]
    pub(crate) pending_review_sha: Option<String>,
    /// Whether `session_id` refers to a conversation the agent CLI actually
    /// created.
    ///
    /// - `None`: legacy entries, and backends that honor Gru's pre-generated
    ///   ID (Claude, Codex, Pi). Interpretation is backend-dependent — see
    ///   [`is_session_established`].
    /// - `Some(false)`: the backend assigns its own ID
    ///   ([`AgentBackend::assigns_session_id`]) and it hasn't been captured
    ///   yet, so `session_id` is still Gru's placeholder UUID.
    /// - `Some(true)`: the backend-assigned ID was captured and persisted
    ///   via [`persist_captured_session_id`].
    ///
    /// [`AgentBackend::assigns_session_id`]: crate::agent::AgentBackend::assigns_session_id
    #[serde(default)]
    pub(crate) session_established: Option<bool>,
    /// Directory the agent actually runs in, when it differs from `worktree`.
    ///
    /// A default `gru prompt` registers an ad-hoc workspace as `worktree` but
    /// runs the agent in the caller's current directory (possibly another
    /// minion's checkout). `gru clean` treats this path as owned too, so it
    /// never deletes files a running prompt is working in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) run_dir: Option<PathBuf>,

    /// Whether `worktree` is a Gru-created checkout directory (as opposed to
    /// one `gru prompt` borrowed). Recorded by `gru prompt`; `None` for older
    /// entries and for `do`/`adopt`/`review`, which are always managed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) managed_checkout: Option<bool>,

    /// How many questions this Minion has posted, on its issue and its PR.
    #[serde(default)]
    pub(crate) questions_asked: u32,

    /// The number in the marker of the last question Gru tried to post. Ahead
    /// of `questions_asked` if a post failed: GitHub may have accepted the
    /// comment anyway, so its number isn't used again.
    #[serde(default)]
    pub(crate) last_question_number: u32,

    /// Set when a question is posted, cleared once an agent run that was told
    /// to look for the answer succeeds. Outlives the `Waiting` phase, so the
    /// next resume still mentions the question if that run is interrupted.
    #[serde(default)]
    pub(crate) answer_pending: bool,

    /// Set when the agent ended its turn without pushing its commits, cleared once the branch is on GitHub. Until then Gru doesn't
    /// push the branch itself, even if a later run fails: the agent may have
    /// held it back because its review wasn't finished.
    #[serde(default)]
    pub(crate) branch_held_back: bool,

    /// Comment ID of the newest reply to a question whose resume failed, or of
    /// the question itself if it failed without an answer. The Lab waits for a newer reply before it tries again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed_answer: Option<u64>,

    /// Comment ID of the last question posted on the issue. `None` if GitHub's reply didn't
    /// say, or if an older version posted it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) question_comment_id: Option<u64>,

    /// Someone talked to the agent since the last question, with
    /// `gru resume --prompt` or `gru attach`. That may have been the answer, so
    /// Gru doesn't claim that there was none.
    #[serde(default)]
    pub(crate) input_since_question: bool,

    /// The open question on the Minion's PR. Set from posting it until an agent
    /// run that got the answer succeeds. While it is set, the PR monitor only
    /// looks for the answer. Its phase stays `MonitoringPr`, or `Completed` if
    /// the monitor's time ran out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pr_question: Option<PrQuestion>,

    /// The PR may still be labelled `gru:waiting` although `pr_question` is
    /// closed. The label holds the PR, so it is removed last, and removing it is
    /// retried while this is set.
    #[serde(default)]
    pub(crate) waiting_label_left: bool,

    /// GitHub refused to start CI jobs on the PR over billing. Cleared, together
    /// with `gru:blocked`, once the checks have run. Until then, the auto-merge
    /// sweep leaves the PR alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ci_refusal: Option<CiRefusal>,

    /// Processes that were still running when `gru stop` gave up, so that the
    /// next one finds them even if nothing else ties them to the Minion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stop_survivors: Vec<StopSurvivor>,

    /// Node IDs of the PR comments the agent got as replies to its questions, so
    /// the PR monitor doesn't hand them to it again as new comments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) answered_comments: Vec<String>,

    /// Set by `gru do --no-questions` or `questions = false` in the config:
    /// the agent is told not to ask, and any question it asks is ignored.
    #[serde(default)]
    pub(crate) no_questions: bool,
}

/// Initial `session_established` value for a newly registered minion.
///
/// `Some(false)` when the backend assigns its own session ID (the
/// pre-generated `session_id` is a placeholder until captured), `None`
/// otherwise.
pub(crate) fn initial_session_established(backend: &dyn AgentBackend) -> Option<bool> {
    if backend.assigns_session_id() {
        Some(false)
    } else {
        None
    }
}

/// Whether a minion's stored `session_id` refers to a real agent conversation
/// that resume/attach can safely continue.
///
/// - For backends that honor Gru's pre-generated ID, only an explicit
///   `Some(false)` means unestablished, so legacy `None` entries keep working.
/// - For backends that assign their own ID, only `Some(true)` counts. Entries
///   written before capture support existed (`None`) hold a synthetic UUID
///   and must not be passed to the CLI.
pub(crate) fn is_session_established(
    backend: &dyn AgentBackend,
    session_established: Option<bool>,
) -> bool {
    if backend.assigns_session_id() {
        session_established == Some(true)
    } else {
        session_established != Some(false)
    }
}

/// Records a backend-assigned session ID on a minion's registry entry and
/// marks the session as established.
///
/// Rejects IDs that aren't valid UUIDs, since every resume path parses
/// `session_id` as one.
fn apply_captured_session_id(
    registry: &mut MinionRegistry,
    minion_id: &str,
    session_id: &str,
) -> Result<()> {
    uuid::Uuid::parse_str(session_id).with_context(|| {
        format!("Backend-assigned session ID '{session_id}' is not a valid UUID")
    })?;
    registry.update(minion_id, |info| {
        info.session_id = session_id.to_string();
        info.session_established = Some(true);
    })
}

/// Persists a backend-assigned session ID to the registry. Errors (invalid
/// ID, lock timeout, I/O) are propagated so the caller can abort the run
/// rather than continue with a stale placeholder on disk.
pub(crate) async fn persist_captured_session_id(
    minion_id: String,
    session_id: String,
) -> Result<()> {
    with_registry(move |registry| apply_captured_session_id(registry, &minion_id, &session_id))
        .await
}

/// Default agent name for backwards compatibility with existing registry entries
fn default_agent_name() -> String {
    "claude".to_string()
}

/// Deserializes the `issue` field with backward compatibility:
/// - `null` or missing → `None`
/// - `0` → `None` (legacy sentinel for "no issue")
/// - any positive number → `Some(n)`
fn deserialize_issue<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<u64> = Option::deserialize(deserializer)?;
    match value {
        Some(0) => Ok(None),
        other => Ok(other),
    }
}

impl MinionInfo {
    /// Moves the minion to `phase`. When it becomes `Failed`, the phase it was
    /// in is kept in `failed_phase`; any other phase clears that record. Marking
    /// an already-`Failed` minion again keeps the original record.
    pub(crate) fn set_phase(&mut self, phase: OrchestrationPhase) {
        if phase != OrchestrationPhase::Failed {
            self.failed_phase = None;
        } else if self.orchestration_phase != OrchestrationPhase::Failed {
            self.failed_phase = Some(self.orchestration_phase.clone());
        }
        self.orchestration_phase = phase;
    }

    /// How many more questions this Minion may ask.
    pub(crate) fn questions_left(&self) -> u32 {
        if self.no_questions {
            0
        } else {
            MAX_QUESTIONS.saturating_sub(self.questions_asked)
        }
    }

    /// Whether this Minion asked a question and no agent run has dealt with the
    /// answer yet, whether it is still waiting or its resume was interrupted.
    pub(crate) fn has_open_question(&self) -> bool {
        self.answer_pending || self.orchestration_phase == OrchestrationPhase::Waiting
    }

    /// Whether this Minion can't go on before someone answers its question, on
    /// its issue or its PR. Its `--timeout` deadline may pass meanwhile; that
    /// isn't its fault, so it doesn't fail for it.
    pub(crate) fn waits_for_answer(&self) -> bool {
        self.orchestration_phase == OrchestrationPhase::Waiting || self.pr_question.is_some()
    }

    /// Records that someone talks to the agent directly, which may answer its
    /// open question.
    pub(crate) fn note_attached(&mut self) {
        self.input_since_question |= self.has_open_question();
        if let Some(question) = &mut self.pr_question {
            question.other_input = true;
        }
    }

    /// Whether the Minion's `--timeout` deadline has passed.
    pub(crate) fn deadline_passed(&self) -> bool {
        self.timeout_deadline.is_some_and(|d| Utc::now() >= d)
    }

    /// Lets the next monitor pass on an answer again that failed before: someone
    /// gave the Minion more time.
    pub(crate) fn retry_pr_answer(&mut self) {
        if let Some(question) = &mut self.pr_question {
            question.failed_answer = None;
        }
    }

    /// The agent name to show users: the profile name when one was used,
    /// otherwise the canonical backend name.
    pub(crate) fn agent_display_name(&self) -> &str {
        self.agent_profile.as_deref().unwrap_or(&self.agent_name)
    }

    /// Returns the checkout path where the git worktree lives.
    ///
    /// New-style minions store the git worktree in `worktree/checkout/`.
    /// Legacy minions have the git worktree directly in `worktree/`.
    /// This method detects the layout at runtime and returns the correct path.
    pub(crate) fn checkout_path(&self) -> PathBuf {
        crate::workspace::resolve_checkout_path(&self.worktree)
    }

    /// Why this Minion's working directory can't be resumed, if it can't.
    ///
    /// Managed Minions (their directory was created by Gru under `work_dir`)
    /// must still contain a `.git` marker: `checkout_path()` falls back to the
    /// metadata dir when `checkout/` is gone. Directories the user chose
    /// (`gru prompt --worktree <dir>` / `--no-worktree`, including
    /// subdirectories of a checkout) only need to exist.
    pub(crate) fn missing_checkout_reason(&self, work_dir: &Path) -> Option<String> {
        if self.is_managed_dir(work_dir) {
            let checkout = self.checkout_path();
            (!checkout.join(".git").exists())
                .then(|| format!("its checkout no longer exists ({})", checkout.display()))
        } else {
            (!self.worktree.exists()).then(|| {
                format!(
                    "its working directory no longer exists ({})",
                    self.worktree.display()
                )
            })
        }
    }

    /// Whether `worktree` is a Gru-created minion directory rather than a
    /// borrowed one.
    ///
    /// `do`, `adopt` and `review` always create `<work_dir>/<owner>/<repo>/<dir>`
    /// (the directory name need not match the branch: adopt/review use the PR
    /// branch). `prompt` borrows arbitrary directories, so it counts as managed
    /// only when its auto-created path ends with its (non-empty) branch. Anything
    /// inside a `checkout/` component is a borrowed subdirectory. Keep in sync
    /// with `Workspace::work_dir` and the prompt workspace setup.
    pub(crate) fn is_managed_dir(&self, work_dir: &Path) -> bool {
        match self.command.as_str() {
            "do" | "adopt" | "review" => return self.worktree.starts_with(work_dir),
            // An explicit flag from `gru prompt` wins, even for a checkout
            // outside `work_dir` (reused PR worktree).
            _ if self.managed_checkout.is_some() => return self.managed_checkout == Some(true),
            _ => {}
        }
        // Legacy prompt entries (no flag): infer from the path.
        let Ok(rel) = self.worktree.strip_prefix(work_dir) else {
            return false;
        };
        // `gru prompt --pr` on a managed checkout registers the minion dir as
        // `worktree` and `<dir>/checkout` as `run_dir`, even when the branch
        // name contains `checkout`.
        if self.run_dir.as_deref() == Some(&self.worktree.join("checkout")) {
            return true;
        }
        // Skip `<owner>/<repo>`: a repo named `checkout` must not make the path
        // look like a borrowed checkout subdirectory.
        let inside_checkout = rel
            .components()
            .skip(2)
            .any(|c| c.as_os_str() == "checkout");
        !inside_checkout && !self.branch.is_empty() && self.worktree.ends_with(&self.branch)
    }

    /// Whether this Minion's working directory is still usable for a resume,
    /// using the shared [`missing_checkout_reason`](Self::missing_checkout_reason)
    /// rule. Falls back to a plain existence check if the workspace is unavailable.
    pub(crate) fn has_resumable_dir(&self) -> bool {
        match Workspace::global() {
            Ok(ws) => self.missing_checkout_reason(ws.work()).is_none(),
            Err(_) => self.worktree.exists(),
        }
    }

    /// Counts a resume toward `attempt_count` (which `gru lab` caps with
    /// `max_resume_attempts`). If the run then stops on a usage quota,
    /// [`record_quota_exit`](Self::record_quota_exit) gives the attempt back.
    ///
    /// Continuing after a question isn't counted: the Minion stopped on purpose.
    /// If that run is interrupted, its phase is no longer `Waiting`, so further
    /// attempts count as usual.
    pub(crate) fn record_resume_attempt(&mut self) {
        if self.orchestration_phase == OrchestrationPhase::Waiting {
            return;
        }
        self.attempt_count = self.attempt_count.saturating_add(1);
    }

    /// When this Minion's quota pause ends: its recorded pause, or the latest
    /// shared pause on an agent it waits for, if a peer has extended one
    /// since (the retry waits for that). Once the recorded pause has passed it is returned as is: a
    /// later, unrelated pause on the same agent isn't this Minion's.
    /// `None` if the Minion was never paused on quota.
    pub(crate) fn quota_pause_end(&self) -> Option<DateTime<Utc>> {
        self.quota_pause_end_with(crate::agent_quota::pause_end)
    }

    fn quota_pause_end_with(
        &self,
        shared: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let recorded = self.quota_paused_until?;
        if recorded <= Utc::now() {
            return Some(recorded);
        }
        let shared_ends = self.quota_targets.iter().filter_map(shared);
        Some(shared_ends.fold(recorded, DateTime::max))
    }

    /// The backend, binary and model this Minion's agent would run on if
    /// resumed now with `config`.
    pub(crate) fn current_quota_target(
        &self,
        config: Option<&crate::config::LabConfig>,
    ) -> QuotaTarget {
        let agent = crate::agent_registry::recorded_agent_cli_name(
            &self.agent_name,
            self.agent_profile.as_deref(),
            config,
        );
        crate::agent_registry::quota_target(&agent, config)
    }

    /// Records that the agent run stopped on an exhausted usage quota: pauses
    /// the Minion until `until` and undoes the attempt this run's resume
    /// counted. Hitting a quota says nothing about whether the task can
    /// succeed, so it must not move the Minion toward being marked exhausted,
    /// even when the resume that hit it was already at the cap.
    ///
    /// Every agent run of an existing Minion goes through a resume that
    /// counted itself; a brand-new Minion's first run is at zero, so the
    /// refund saturates there.
    /// `targets` are the paused agents it waits for.
    pub(crate) fn record_quota_exit(&mut self, until: DateTime<Utc>, targets: Vec<QuotaTarget>) {
        self.quota_paused_until = Some(until);
        self.quota_targets = targets;
        self.attempt_count = self.attempt_count.saturating_sub(1);
    }

    /// Clears the PID and its associated start time.
    pub(crate) fn clear_pid(&mut self) {
        self.pid = None;
        self.pid_start_time = None;
    }

    /// Returns `true` if this minion's command has a PR monitoring lifecycle
    /// (i.e., it creates PRs and should be woken for reviews/conflicts).
    ///
    /// Only `"do"`, the legacy `"fix"` alias, and `"adopt"` qualify. One-shot
    /// commands like `"review"` and `"prompt"` exit immediately when resumed
    /// past the agent phase.
    pub(crate) fn has_pr_monitoring_lifecycle(&self) -> bool {
        is_pr_monitoring_command(&self.command)
    }

    /// Checks whether this minion's process is still alive, accounting for PID reuse.
    ///
    /// Returns `true` only if:
    /// 1. A PID is recorded
    /// 2. The process exists (via `kill(pid, 0)`)
    /// 3. The process start time matches what was recorded at spawn (if available)
    ///
    /// If `pid_start_time` is `None` (legacy entries), falls back to the basic kill check.
    ///
    /// Also `true` while a process that outlived `gru stop` is alive, so that
    /// nothing else is started next to it.
    pub(crate) fn is_running(&self) -> bool {
        self.live_process().is_some()
    }

    /// PID and start time of the process that makes the Minion count as
    /// running: the recorded one, else one that outlived `gru stop`.
    pub(crate) fn live_process(&self) -> Option<(u32, Option<i64>)> {
        let recorded = self.pid.map(|pid| (pid, self.pid_start_time));
        let survivors = self
            .stop_survivors
            .iter()
            // Without a start time, the PID could be anybody's by now.
            .filter(|s| s.start_time.is_some())
            .map(|s| (s.pid, s.start_time));
        recorded
            .into_iter()
            .chain(survivors)
            .find(|(pid, start_time)| is_process_alive_with_start_time(*pid, *start_time))
    }

    /// Records a worker this process just started. Returns `false`, and changes
    /// nothing, if the entry already has another live process: the worker may
    /// have recorded its agent's PID while we waited for the registry lock, and
    /// nothing would restore that PID until the agent ends.
    pub(crate) fn record_started_worker(&mut self, pid: u32, start_time: Option<i64>) -> bool {
        let overtaken = self.pid.is_some_and(|recorded| {
            recorded != pid
                && recorded != std::process::id()
                && is_process_alive_with_start_time(recorded, self.pid_start_time)
        });
        if overtaken {
            return false;
        }
        self.pid = Some(pid);
        self.pid_start_time = start_time;
        self.mode = MinionMode::Autonomous;
        true
    }

    /// Like [`Self::is_running`], but on macOS/Linux also requires a recorded
    /// `pid_start_time`, so a legacy PID that may have been reused doesn't
    /// count. `gru do`'s existing-minion check and Lab's PID stamping both use
    /// this so they agree on what a live owner is.
    pub(crate) fn is_validated_running(&self) -> bool {
        self.is_running()
            && (self.pid_start_time.is_some()
                || !cfg!(any(target_os = "macos", target_os = "linux")))
    }
}

/// Returns `true` if the given command has a PR monitoring lifecycle
/// (creates PRs and should be woken for reviews/conflicts).
///
/// Only `"do"`, the legacy `"fix"` alias, and `"adopt"` (an existing PR
/// handed to a Minion) qualify. One-shot commands like `"review"` and
/// `"prompt"` exit immediately when resumed past the agent phase.
pub(crate) fn is_pr_monitoring_command(command: &str) -> bool {
    command == "do" || command == "fix" || command == "adopt"
}

/// A process of a Minion that outlived `gru stop`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct StopSurvivor {
    pub(crate) pid: u32,
    pub(crate) start_time: Option<i64>,
    /// Start time as the process table shows it, for platforms where
    /// `get_process_start_time` can't tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started: Option<String>,
}

/// Checks whether a process with the given PID is still alive.
///
/// Uses `kill(pid, 0)` on Unix (signal 0 checks process existence without delivering a signal).
/// Returns `true` if the process exists and is owned by the current user.
/// Returns `false` if the process does not exist, or exists but is owned by a different user
/// (EPERM). Since Gru spawns Claude processes as the same user, EPERM is not expected in practice.
///
/// **Warning:** This does NOT detect PID reuse. Prefer [`is_process_alive_with_start_time`]
/// or [`MinionInfo::is_running`] when a recorded start time is available.
pub(crate) fn is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Guard against PIDs that cannot be represented as a positive i32: kill() with a
        // negative pid sends to a process group instead of a single process.
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        // kill(pid, 0) is always safe to call — it performs a permission check without
        // delivering any signal.
        unsafe { libc::kill(pid_i32, 0) == 0 }
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Like [`is_process_alive`], but also verifies the process start time to detect PID reuse.
///
/// If `recorded_start_time` is `Some`, the OS-reported start time for the PID is compared
/// against it. If they differ, the PID was recycled to a different process and this returns
/// `false`. If `recorded_start_time` is `None` (legacy entries), falls back to the basic
/// kill-signal check.
pub(crate) fn is_process_alive_with_start_time(pid: u32, recorded_start_time: Option<i64>) -> bool {
    if !is_process_alive(pid) {
        return false;
    }

    // If we have a recorded start time, verify the PID still belongs to the same process.
    if let Some(recorded) = recorded_start_time {
        match get_process_start_time(pid) {
            Some(actual) if actual != recorded => {
                log::debug!(
                    "PID {} recycled: recorded start_time={}, actual={}",
                    pid,
                    recorded,
                    actual
                );
                return false;
            }
            Some(_) => {
                // PID still belongs to the same process.
            }
            None => {
                // Couldn't query start time (process may have just exited between
                // the kill() check and this query). Fall through to return true —
                // callers like gru stop will simply get ESRCH when they try to
                // signal the PID, which is harmless.
            }
        }
    }

    true
}

/// Returns the start time (seconds since epoch) of a process, or `None` if unavailable.
///
/// On macOS, uses `proc_pidinfo` with `PROC_PIDTBSDINFO`.
/// On Linux, reads `/proc/<pid>/stat` and combines with boot time from `/proc/stat`.
#[cfg(unix)]
pub(crate) fn get_process_start_time(pid: u32) -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        get_process_start_time_macos(pid)
    }
    #[cfg(target_os = "linux")]
    {
        get_process_start_time_linux(pid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(not(unix))]
pub(crate) fn get_process_start_time(_pid: u32) -> Option<i64> {
    None
}

#[cfg(target_os = "macos")]
fn get_process_start_time_macos(pid: u32) -> Option<i64> {
    // Use `proc_pidinfo` with PROC_PIDTBSDINFO to get the process start time.
    // This avoids needing the kinfo_proc struct from libc (not exposed for macOS).
    use std::mem;

    // proc_bsdinfo struct layout (from <sys/proc_info.h>)
    #[repr(C)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: libc::uid_t,
        pbi_gid: libc::gid_t,
        pbi_ruid: libc::uid_t,
        pbi_rgid: libc::gid_t,
        pbi_svuid: libc::uid_t,
        pbi_svgid: libc::gid_t,
        _rfu_1: u32,
        pbi_comm: [libc::c_char; 16], // MAXCOMLEN
        pbi_name: [libc::c_char; 32], // 2 * MAXCOMLEN
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    const PROC_PIDTBSDINFO: libc::c_int = 3;

    extern "C" {
        fn proc_pidinfo(
            pid: libc::c_int,
            flavor: libc::c_int,
            arg: u64,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }

    let mut info: ProcBsdInfo = unsafe { mem::zeroed() };
    let size = mem::size_of::<ProcBsdInfo>() as libc::c_int;

    let ret = unsafe {
        proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };

    if ret <= 0 {
        return None;
    }

    Some(info.pbi_start_tvsec as i64)
}

#[cfg(target_os = "linux")]
fn get_process_start_time_linux(pid: u32) -> Option<i64> {
    // Read /proc/<pid>/stat to get start time in clock ticks since boot
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // Field 22 (1-indexed) is starttime. The comm field (2) may contain spaces/parens,
    // so find the last ')' first.
    let after_comm = stat.rfind(')')? + 2; // skip ") "
    let fields: Vec<&str> = stat[after_comm..].split_whitespace().collect();
    // starttime is field 20 after comm (0-indexed from after_comm)
    let start_ticks: u64 = fields.get(19)?.parse().ok()?;

    // Get system boot time from /proc/stat
    let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
    let btime_line = proc_stat.lines().find(|l| l.starts_with("btime "))?;
    let boot_time: i64 = btime_line.split_whitespace().nth(1)?.parse().ok()?;

    let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks_per_sec <= 0 {
        return None;
    }

    Some(boot_time + (start_ticks as i64 / ticks_per_sec))
}

/// Root structure for the minions registry file
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryData {
    minions: HashMap<String, MinionInfo>,
}

/// Registry for tracking all Minions managed by this Lab
///
/// The registry stores persistent metadata about Minions including:
/// - What command spawned them
/// - What repo and issue they're working on
/// - Associated PR numbers
/// - Start time and status
///
/// The registry is stored at `~/.gru/state/minions.json` and uses atomic
/// writes (temp file + rename) to prevent corruption.
///
/// File locking ensures that concurrent access to the registry is properly serialized.
pub(crate) struct MinionRegistry {
    /// Path to the registry file
    registry_path: PathBuf,
    /// In-memory registry data
    data: RegistryData,
    /// Lock file handle - holding this keeps the exclusive lock
    _lock_file: File,
}

impl MinionRegistry {
    /// Loads the registry from disk, or creates a new empty registry if the file doesn't exist
    ///
    /// # Arguments
    ///
    /// * `state_dir` - Optional custom state directory path. If None, uses `~/.gru/state/`.
    ///   This parameter is primarily for testing with isolated temp directories.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The state directory cannot be accessed
    /// - The registry file exists but cannot be read
    /// - The registry file contains invalid JSON
    pub(crate) fn load(state_dir: Option<&Path>) -> Result<Self> {
        let state_path = if let Some(custom_dir) = state_dir {
            // Test path: use provided directory and ensure it exists
            fs::create_dir_all(custom_dir)
                .with_context(|| format!("Failed to create state directory: {:?}", custom_dir))?;
            custom_dir.to_path_buf()
        } else {
            // Production path: use cached workspace
            Workspace::global()?.state().to_path_buf()
        };

        let registry_path = state_path.join("minions.json");
        let lock_path = state_path.join("minions.json.lock");

        // Open or create lock file
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("Failed to open lock file: {:?}", lock_path))?;

        // Acquire exclusive lock with timeout to avoid deadlock from hung processes
        lock_with_timeout(&lock_file)
            .with_context(|| format!("Failed to acquire exclusive lock on {:?}", lock_path))?;

        // Load existing registry or create new one
        let data = if registry_path.exists() {
            let contents = fs::read_to_string(&registry_path)
                .with_context(|| format!("Failed to read registry file: {:?}", registry_path))?;

            serde_json::from_str(&contents)
                .with_context(|| format!("Failed to parse registry JSON: {:?}", registry_path))?
        } else {
            RegistryData {
                minions: HashMap::new(),
            }
        };

        Ok(MinionRegistry {
            registry_path,
            data,
            _lock_file: lock_file,
        })
    }

    /// Saves the registry to disk using atomic writes (temp file + rename)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The temp file cannot be created
    /// - The JSON cannot be serialized
    /// - The file cannot be written
    /// - The rename operation fails
    pub(crate) fn save(&self) -> Result<()> {
        // Serialize to pretty JSON
        let json = serde_json::to_string_pretty(&self.data)
            .context("Failed to serialize registry to JSON")?;

        // Write to temporary file in the same directory
        let temp_path = self.registry_path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)
            .with_context(|| format!("Failed to create temp file: {:?}", temp_path))?;

        file.write_all(json.as_bytes())
            .with_context(|| format!("Failed to write to temp file: {:?}", temp_path))?;

        file.sync_all()
            .with_context(|| format!("Failed to sync temp file: {:?}", temp_path))?;

        drop(file); // Close the file before renaming

        // Atomically rename temp file to registry file
        fs::rename(&temp_path, &self.registry_path).with_context(|| {
            format!(
                "Failed to rename temp file {:?} to {:?}",
                temp_path, self.registry_path
            )
        })?;

        Ok(())
    }

    /// Registers a new Minion in the registry
    ///
    /// # Arguments
    ///
    /// * `minion_id` - Unique minion identifier (e.g., "M001")
    /// * `info` - Metadata about the Minion
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A Minion with the same ID already exists
    /// - The registry cannot be saved to disk
    pub(crate) fn register(&mut self, minion_id: String, info: MinionInfo) -> Result<()> {
        if self.data.minions.contains_key(&minion_id) {
            anyhow::bail!("Minion {} is already registered", minion_id);
        }

        self.data.minions.insert(minion_id, info);
        self.save()
            .context("Failed to save registry after registering Minion")?;
        Ok(())
    }

    /// Undoes a review wake-up (`Completed` -> `MonitoringPr`), but only if the
    /// entry is still `MonitoringPr`: a concurrent resume may already have
    /// retired it as `Failed`, and that outcome must not be overwritten.
    /// Returns whether the rollback was applied.
    pub(crate) fn revert_wake_if_monitoring(&mut self, minion_id: &str) -> Result<bool> {
        match self.get(minion_id).map(|i| i.orchestration_phase.clone()) {
            Some(OrchestrationPhase::MonitoringPr) => {
                self.update(minion_id, |i| {
                    i.set_phase(OrchestrationPhase::Completed);
                    i.wake_reason = None;
                })?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Updates an existing Minion's metadata
    ///
    /// # Arguments
    ///
    /// * `minion_id` - Unique minion identifier
    /// * `update_fn` - Function that takes a mutable reference to the MinionInfo and updates it
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The Minion ID does not exist in the registry
    /// - The registry cannot be saved to disk
    pub(crate) fn update<F>(&mut self, minion_id: &str, update_fn: F) -> Result<()>
    where
        F: FnOnce(&mut MinionInfo),
    {
        let info = self
            .data
            .minions
            .get_mut(minion_id)
            .with_context(|| format!("Minion {} not found in registry", minion_id))?;

        update_fn(info);

        self.save()
            .context("Failed to save registry after updating Minion")?;
        Ok(())
    }

    /// Marks every Completed entry for `(repo, pr)` as `pr_merged`, saving once so
    /// the group is persisted atomically (all entries or none). Returns the count marked.
    pub(crate) fn mark_pr_merged(&mut self, repo: &str, pr: &str) -> Result<usize> {
        let mut count = 0;
        for info in self.data.minions.values_mut() {
            if info.repo == repo
                && info.pr.as_deref() == Some(pr)
                && info.orchestration_phase == OrchestrationPhase::Completed
                && !info.pr_merged
            {
                info.pr_merged = true;
                count += 1;
            }
        }
        if count > 0 {
            self.save()
                .context("Failed to save registry after marking PR merged")?;
        }
        Ok(count)
    }

    /// Creates a boxed callback that registers a child PID in the minion
    /// registry when the agent process spawns.
    ///
    /// If `mode` is `Some`, the minion's mode is also updated (e.g. to
    /// `Autonomous`). All callbacks unconditionally set `pid` and
    /// `last_activity`.
    ///
    /// The agent runner awaits the update before it returns, so it can't land
    /// after the cleanup of an agent that exits immediately and mark the Minion
    /// as running again. Failures are only logged.
    pub(crate) fn pid_callback(minion_id: String, mode: Option<MinionMode>) -> SpawnCallback {
        Box::new(move |pid: u32| {
            // Capture the process start time immediately so we can detect PID reuse later.
            let start_time = get_process_start_time(pid);
            Box::pin(async move {
                let id = minion_id.clone();
                let result = with_registry(move |registry| {
                    registry.update(&id, |info| {
                        info.pid = Some(pid);
                        info.pid_start_time = start_time;
                        if let Some(m) = mode {
                            info.mode = m;
                        }
                        info.last_activity = Utc::now();
                    })
                })
                .await;
                if let Err(e) = result {
                    log::warn!("pid_callback: failed to update registry for {minion_id}: {e:#}");
                }
            })
        })
    }

    /// Returns all Minions in the registry
    pub(crate) fn list(&self) -> Vec<(String, MinionInfo)> {
        self.data
            .minions
            .iter()
            .map(|(id, info)| (id.clone(), info.clone()))
            .collect()
    }

    /// Checks if a Minion exists in the registry
    #[cfg(test)]
    pub(crate) fn exists(&self, minion_id: &str) -> bool {
        self.data.minions.contains_key(minion_id)
    }

    /// Gets a Minion's metadata by ID
    pub(crate) fn get(&self, minion_id: &str) -> Option<&MinionInfo> {
        self.data.minions.get(minion_id)
    }

    /// Finds all non-archived Minions associated with a specific issue in a specific repo.
    ///
    /// Archived entries (`archived_at.is_some()`) are intentionally excluded:
    /// no current caller needs them, and lab's PID-stamping loop previously stamped
    /// live PIDs onto archived entries, causing a respawn loop (issue #857). Hiding
    /// them at the registry layer prevents the corruption pattern from recurring.
    ///
    /// If a future caller ever needs archived results, add a sibling accessor
    /// (e.g. `find_by_issue_including_archived`) rather than removing this filter.
    ///
    /// Callers should check [`MinionInfo::is_running`] to determine which
    /// Minions among the returned (non-archived) entries are actually running.
    pub(crate) fn find_by_issue(&self, repo: &str, issue: u64) -> Vec<(String, MinionInfo)> {
        self.data
            .minions
            .iter()
            .filter(|(_, info)| {
                info.repo == repo && info.issue == Some(issue) && info.archived_at.is_none()
            })
            .map(|(id, info)| (id.clone(), info.clone()))
            .collect()
    }

    /// Removes a Minion from the registry
    ///
    /// # Errors
    ///
    /// Returns an error if the registry cannot be saved to disk
    pub(crate) fn remove(&mut self, minion_id: &str) -> Result<Option<MinionInfo>> {
        let removed = self.data.minions.remove(minion_id);
        if removed.is_some() {
            self.save()
                .context("Failed to save registry after removing Minion")?;
        }
        Ok(removed)
    }

    /// Stamp `archived_at` on a batch of minions in a single save.
    ///
    /// Only archives entries that are still `Stopped` and not yet archived.
    /// Returns the number of entries archived.
    ///
    /// # Errors
    ///
    /// Returns an error if the registry cannot be saved to disk.
    pub(crate) fn archive_batch(
        &mut self,
        minion_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let mut count = 0;
        for id in minion_ids {
            if let Some(info) = self.data.minions.get_mut(id) {
                if info.mode == MinionMode::Stopped && info.archived_at.is_none() {
                    info.archived_at = Some(now);
                    count += 1;
                }
            }
        }
        if count > 0 {
            self.save()
                .context("Failed to save registry after archiving")?;
        }
        Ok(count)
    }

    /// Moves each listed Minion's recorded quota pause out to the given time,
    /// if it has one and the new time is later, in a single save operation.
    ///
    /// Returns the number of Minions changed.
    ///
    /// # Errors
    ///
    /// Returns an error if the registry cannot be saved to disk.
    pub(crate) fn extend_quota_pauses(
        &mut self,
        extensions: &[(String, DateTime<Utc>)],
    ) -> Result<usize> {
        let mut count = 0;
        for (id, end) in extensions {
            if let Some(info) = self.data.minions.get_mut(id) {
                if info
                    .quota_paused_until
                    .is_some_and(|recorded| *end > recorded)
                {
                    info.quota_paused_until = Some(*end);
                    count += 1;
                }
            }
        }
        if count > 0 {
            self.save()
                .context("Failed to save registry after extending quota pauses")?;
        }
        Ok(count)
    }

    /// Removes multiple Minions from the registry in a single save operation.
    ///
    /// Returns the number of minions actually removed (i.e., that existed in the registry).
    ///
    /// # Errors
    ///
    /// Returns an error if the registry cannot be saved to disk.
    pub(crate) fn remove_batch(&mut self, minion_ids: &[String]) -> Result<usize> {
        let mut count = 0;
        for id in minion_ids {
            if self.data.minions.remove(id).is_some() {
                count += 1;
            }
        }
        if count > 0 {
            self.save()
                .context("Failed to save registry after batch removal")?;
        }
        Ok(count)
    }
}

/// Test fixtures shared by modules that build registry entries.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A Stopped `claude` Minion for issue #42 with sensible defaults.
    pub(crate) fn minion_info() -> MinionInfo {
        let now = Utc::now();
        MinionInfo {
            repo: "fotoetienne/gru".to_string(),
            issue: Some(42),
            command: "do".to_string(),
            prompt: "Do issue #42".to_string(),
            started_at: now,
            branch: "minion/issue-42-M001".to_string(),
            worktree: PathBuf::from("/tmp/test"),
            status: "active".to_string(),
            pr: None,
            session_id: uuid::Uuid::new_v4().to_string(),
            pid: None,
            pid_start_time: None,
            mode: MinionMode::Stopped,
            last_activity: now,
            orchestration_phase: OrchestrationPhase::Setup,
            failed_phase: None,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Registry tests default to a running (Autonomous) Minion.
    fn test_minion_info() -> MinionInfo {
        MinionInfo {
            mode: MinionMode::Autonomous,
            ..test_support::minion_info()
        }
    }

    #[test]
    fn test_attaching_may_answer_the_question() {
        let mut info = test_minion_info();
        info.note_attached();
        assert!(!info.input_since_question && info.pr_question.is_none());

        // An entry saved before `other_input` existed.
        let question = serde_json::from_str(r#"{"n": 1, "text": "A or B?"}"#).unwrap();
        info.pr_question = Some(question);
        assert!(!info.pr_question.as_ref().unwrap().other_input);
        info.note_attached();
        assert!(!info.input_since_question, "nothing asked on the issue");
        let saved = serde_json::to_string(&info).unwrap();
        let info: MinionInfo = serde_json::from_str(&saved).unwrap();
        assert!(info.pr_question.unwrap().other_input);

        let mut info = test_minion_info();
        info.answer_pending = true;
        info.note_attached();
        assert!(info.input_since_question);
    }

    #[test]
    fn test_set_phase_records_where_the_minion_failed() {
        let mut info = test_minion_info();
        info.set_phase(OrchestrationPhase::RunningAgent);
        assert_eq!(info.failed_phase, None);
        info.set_phase(OrchestrationPhase::Failed);
        assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));

        // Failing again (e.g. an expired deadline on resume) keeps the record,
        // and it survives a round trip through the registry file.
        info.set_phase(OrchestrationPhase::Failed);
        let json = serde_json::to_string(&info).unwrap();
        let mut info: MinionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(info.failed_phase, Some(OrchestrationPhase::RunningAgent));

        info.set_phase(OrchestrationPhase::CreatingPr);
        assert_eq!(info.failed_phase, None);

        // An entry that failed before the phase was recorded stays unknown.
        info.orchestration_phase = OrchestrationPhase::Failed;
        info.set_phase(OrchestrationPhase::Failed);
        assert_eq!(info.failed_phase, None);
    }

    #[test]
    fn test_missing_checkout_reason_managed_and_external() {
        let tmp = tempdir().unwrap();
        let work = tmp.path().join("work");
        let mut info = test_minion_info();
        info.command = "do".to_string();

        // Managed: metadata dir survives but checkout/ is gone.
        info.worktree = work.join("o/r/minion/issue-42-M001");
        std::fs::create_dir_all(&info.worktree).unwrap();
        assert!(info.missing_checkout_reason(&work).is_some());
        let checkout = info.worktree.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: x").unwrap();
        assert!(info.missing_checkout_reason(&work).is_none());

        // Managed minion under a repo literally named `checkout`.
        info.worktree = work.join("o/checkout/minion/issue-9-M003");
        std::fs::create_dir_all(&info.worktree).unwrap();
        assert!(info.missing_checkout_reason(&work).is_some());
        info.worktree = checkout.parent().unwrap().to_path_buf();

        // Borrowed subdir of a checkout (prompt, empty branch): existence only.
        info.command = "prompt".to_string();
        info.branch = String::new();
        info.worktree = checkout.join("src");
        assert!(info.missing_checkout_reason(&work).is_some());
        std::fs::create_dir_all(&info.worktree).unwrap();
        assert!(info.missing_checkout_reason(&work).is_none());

        // Adopt/review dirs are named after the PR, not the minion branch.
        for cmd in ["adopt", "review"] {
            info.command = cmd.to_string();
            info.branch = "feature/x".to_string();
            info.worktree = work.join("o/r/minion/pr-7-M002");
            std::fs::create_dir_all(&info.worktree).unwrap();
            assert!(info.missing_checkout_reason(&work).is_some(), "{cmd}");
        }

        // Prompt records ownership explicitly: a managed PR checkout whose dir
        // isn't named after the branch, and a borrowed dir that happens to match.
        info.command = "prompt".to_string();
        info.branch = "feature/x".to_string();
        info.worktree = work.join("o/r/minion/pr-8-M004");
        std::fs::create_dir_all(&info.worktree).unwrap();
        info.managed_checkout = Some(true);
        assert!(info.missing_checkout_reason(&work).is_some());
        info.managed_checkout = Some(false);
        assert!(info.missing_checkout_reason(&work).is_none());
        info.managed_checkout = None;
        // Explicit flag outside work_dir (reused PR worktree): parent of a
        // removed `checkout/` must not pass.
        let outside = tmp.path().join("outside/pr-checkout-parent");
        std::fs::create_dir_all(&outside).unwrap();
        info.worktree = outside;
        info.managed_checkout = Some(true);
        assert!(info.missing_checkout_reason(&work).is_some());
        info.managed_checkout = None;
        // Legacy entry (no flag): `run_dir == worktree/checkout` marks a managed
        // prompt checkout, even for a branch/path containing `checkout`.
        info.worktree = work.join("o/r/minion/feature/checkout");
        std::fs::create_dir_all(&info.worktree).unwrap();
        info.branch = "feature/checkout".to_string();
        info.run_dir = Some(info.worktree.join("checkout"));
        assert!(info.missing_checkout_reason(&work).is_some());
        info.run_dir = None;

        // External prompt dir: needs to exist, not to contain `.git`.
        info.command = "prompt".to_string();
        let ext = tmp.path().join("external");
        info.worktree = ext.clone();
        assert!(info.missing_checkout_reason(&work).is_some());
        std::fs::create_dir_all(&ext).unwrap();
        assert!(info.missing_checkout_reason(&work).is_none());
    }

    #[test]
    fn test_quota_exit_refunds_the_resume_attempt() {
        let until = Utc::now() + chrono::Duration::hours(1);
        let mut info = test_minion_info();
        // A fresh Minion's first run hits the quota: nothing to refund.
        info.record_quota_exit(until, vec![test_quota_target()]);
        assert_eq!(info.attempt_count, 0);
        assert_eq!(info.quota_paused_until, Some(until));

        // One genuine failed resume, then many resumes that hit the quota.
        info.record_resume_attempt();
        for _ in 0..5 {
            info.record_resume_attempt();
            info.record_quota_exit(until, vec![test_quota_target()]);
        }
        assert_eq!(info.attempt_count, 1);

        // A resume at the cap that hits the quota leaves it at the cap, so
        // Lab still resumes it after the reset.
        info.attempt_count = 3;
        info.record_resume_attempt();
        info.record_quota_exit(until, vec![test_quota_target()]);
        assert_eq!(info.attempt_count, 3);

        // A resume after the reset that runs normally counts.
        info.quota_paused_until = None;
        info.record_resume_attempt();
        assert_eq!(info.attempt_count, 4);
    }

    #[test]
    fn test_load_creates_empty_registry() {
        let temp_dir = tempdir().unwrap();
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        assert_eq!(registry.list().len(), 0);
    }

    #[test]
    fn test_mark_pr_merged_marks_all_completed_siblings_and_persists() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        for (id, repo, pr, phase) in [
            ("M001", "o/r", "7", OrchestrationPhase::Completed),
            ("M002", "o/r", "7", OrchestrationPhase::Completed),
            ("M003", "o/r", "8", OrchestrationPhase::Completed),
            ("M004", "x/y", "7", OrchestrationPhase::Completed),
            ("M005", "o/r", "7", OrchestrationPhase::MonitoringPr),
        ] {
            let mut info = test_minion_info();
            info.repo = repo.to_string();
            info.pr = Some(pr.to_string());
            info.orchestration_phase = phase;
            registry.register(id.to_string(), info).unwrap();
        }
        assert_eq!(registry.mark_pr_merged("o/r", "7").unwrap(), 2);
        drop(registry); // release the file lock before reloading
        let reloaded = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let merged: Vec<String> = {
            let mut v: Vec<String> = reloaded
                .list()
                .into_iter()
                .filter(|(_, i)| i.pr_merged)
                .map(|(id, _)| id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(merged, vec!["M001".to_string(), "M002".to_string()]);
    }

    #[test]
    fn test_register_and_list() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();
        registry.register("M001".to_string(), info.clone()).unwrap();

        let list = registry.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, "M001");
        assert_eq!(list[0].1.repo, "fotoetienne/gru");
        assert_eq!(list[0].1.issue, Some(42));
    }

    #[test]
    fn test_register_duplicate_fails() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();
        registry.register("M001".to_string(), info.clone()).unwrap();
        let result = registry.register("M001".to_string(), info);
        assert!(result.is_err());
    }

    #[test]
    fn test_update() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();
        registry.register("M001".to_string(), info).unwrap();

        registry
            .update("M001", |info| {
                info.pr = Some("71".to_string());
                info.status = "idle".to_string();
            })
            .unwrap();

        let updated = registry.get("M001").unwrap();
        assert_eq!(updated.pr, Some("71".to_string()));
        assert_eq!(updated.status, "idle");
    }

    #[test]
    fn test_update_nonexistent_fails() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let result = registry.update("M999", |info| {
            info.status = "idle".to_string();
        });
        assert!(result.is_err());
    }

    #[test]
    fn test_persistence() {
        let temp_dir = tempdir().unwrap();

        let info = test_minion_info();

        // Create registry and register a minion
        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            registry.register("M001".to_string(), info).unwrap();
        }

        // Load registry again and verify data persisted
        {
            let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let list = registry.list();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].0, "M001");
            assert_eq!(list[0].1.repo, "fotoetienne/gru");
        }
    }

    #[test]
    fn test_exists() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        assert!(!registry.exists("M001"));

        let info = test_minion_info();
        registry.register("M001".to_string(), info).unwrap();
        assert!(registry.exists("M001"));
    }

    #[test]
    fn test_get() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        assert!(registry.get("M001").is_none());

        let info = test_minion_info();
        registry.register("M001".to_string(), info).unwrap();
        let retrieved = registry.get("M001").unwrap();
        assert_eq!(retrieved.repo, "fotoetienne/gru");
        assert_eq!(retrieved.issue, Some(42));
    }

    #[test]
    fn test_remove() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();

        registry.register("M001".to_string(), info).unwrap();
        assert!(registry.exists("M001"));

        let removed = registry.remove("M001").unwrap();
        assert!(removed.is_some());
        assert!(!registry.exists("M001"));

        // Removing again should return None
        let removed2 = registry.remove("M001").unwrap();
        assert!(removed2.is_none());
    }

    #[test]
    fn test_remove_batch() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();
        registry.register("M001".to_string(), info.clone()).unwrap();
        registry.register("M002".to_string(), info.clone()).unwrap();
        registry.register("M003".to_string(), info).unwrap();
        assert_eq!(registry.list().len(), 3);

        // Batch remove two existing and one non-existent
        let count = registry
            .remove_batch(&["M001".to_string(), "M003".to_string(), "M999".to_string()])
            .unwrap();
        assert_eq!(count, 2);
        assert!(!registry.exists("M001"));
        assert!(registry.exists("M002"));
        assert!(!registry.exists("M003"));

        // Verify persistence
        drop(registry);
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        assert_eq!(registry.list().len(), 1);
        assert!(registry.exists("M002"));
    }

    #[test]
    fn test_remove_batch_empty() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = test_minion_info();
        registry.register("M001".to_string(), info).unwrap();

        // Batch remove with empty list should be a no-op
        let count = registry.remove_batch(&[]).unwrap();
        assert_eq!(count, 0);
        assert!(registry.exists("M001"));
    }

    #[test]
    fn test_session_lifecycle_fields_persisted() {
        let temp_dir = tempdir().unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();

        let info = MinionInfo {
            session_id: session_id.clone(),
            pid: Some(12345),
            mode: MinionMode::Autonomous,
            ..test_minion_info()
        };

        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            registry.register("M001".to_string(), info).unwrap();
        }

        // Reload and verify lifecycle fields persisted
        {
            let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let retrieved = registry.get("M001").unwrap();
            assert_eq!(retrieved.session_id, session_id);
            assert_eq!(retrieved.pid, Some(12345));
            assert_eq!(retrieved.mode, MinionMode::Autonomous);
        }
    }

    #[test]
    fn test_update_lifecycle_fields() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = MinionInfo {
            pid: Some(9999),
            mode: MinionMode::Autonomous,
            ..test_minion_info()
        };

        registry.register("M001".to_string(), info).unwrap();

        // Simulate process exit: clear PID and set mode to Stopped
        registry
            .update("M001", |info| {
                info.clear_pid();
                info.mode = MinionMode::Stopped;
            })
            .unwrap();

        let updated = registry.get("M001").unwrap();
        assert_eq!(updated.pid, None);
        assert_eq!(updated.mode, MinionMode::Stopped);
    }

    #[test]
    fn test_backwards_compatibility_missing_fields() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without the new fields (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "issue": 42,
                    "command": "fix",
                    "prompt": "Fix issue #42",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        // Loading should succeed with defaults applied
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();

        assert_eq!(info.repo, "fotoetienne/gru");
        assert_eq!(info.pid, None);
        assert_eq!(info.mode, MinionMode::Stopped);
        // session_id should get a default UUID
        assert!(!info.session_id.is_empty());
        // token_usage should default to None for old registry entries
        assert!(info.token_usage.is_none());
        // New fields should default correctly
        assert!(info.timeout_deadline.is_none());
        assert_eq!(info.attempt_count, 0);
        assert!(!info.no_watch);
        // issue 42 should deserialize as Some(42)
        assert_eq!(info.issue, Some(42));
    }

    #[test]
    fn test_issue_zero_deserializes_as_none() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Legacy format with "issue": 0 (sentinel for "no issue")
        let json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "issue": 0,
                    "command": "prompt",
                    "prompt": "ad-hoc prompt",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/prompt-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null
                }
            }
        }"#;
        fs::write(&registry_path, json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(info.issue, None, "issue: 0 should deserialize as None");
    }

    #[test]
    fn test_issue_null_deserializes_as_none() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // New format with "issue": null
        let json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "issue": null,
                    "command": "prompt",
                    "prompt": "ad-hoc prompt",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/prompt-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null
                }
            }
        }"#;
        fs::write(&registry_path, json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(info.issue, None, "issue: null should deserialize as None");
    }

    #[test]
    fn test_agent_profile_persists_and_defaults_to_none() {
        let temp_dir = tempdir().unwrap();
        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let info = MinionInfo {
                agent_name: "antigravity".to_string(),
                agent_profile: Some("agy-high".to_string()),
                ..test_minion_info()
            };
            registry.register("M001".to_string(), info).unwrap();
            registry
                .register("M002".to_string(), test_minion_info())
                .unwrap();
        }

        let raw = fs::read_to_string(temp_dir.path().join("minions.json")).unwrap();
        assert!(raw.contains("\"agent_profile\": \"agy-high\""), "{raw}");

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let with_profile = registry.get("M001").unwrap();
        assert_eq!(with_profile.agent_name, "antigravity");
        assert_eq!(with_profile.agent_profile.as_deref(), Some("agy-high"));
        assert_eq!(with_profile.agent_display_name(), "agy-high");

        let plain = registry.get("M002").unwrap();
        assert_eq!(plain.agent_profile, None);
        assert_eq!(plain.agent_display_name(), "claude");
    }

    #[test]
    fn test_legacy_entry_without_agent_profile_deserializes() {
        let temp_dir = tempdir().unwrap();
        let json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "command": "do",
                    "prompt": "/do 1",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-1-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null,
                    "agent_name": "codex"
                }
            }
        }"#;
        fs::write(temp_dir.path().join("minions.json"), json).unwrap();
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(info.agent_profile, None);
        assert_eq!(info.agent_display_name(), "codex");
    }

    #[test]
    fn test_issue_missing_deserializes_as_none() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // New format with issue field omitted entirely
        let json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "command": "prompt",
                    "prompt": "ad-hoc prompt",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/prompt-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null
                }
            }
        }"#;
        fs::write(&registry_path, json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(
            info.issue, None,
            "missing issue field should deserialize as None"
        );
    }

    #[test]
    fn test_issue_serializes_as_option() {
        let temp_dir = tempdir().unwrap();

        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

            let mut info = test_minion_info();
            info.issue = Some(42);
            registry.register("M001".to_string(), info).unwrap();

            let mut info_no_issue = test_minion_info();
            info_no_issue.issue = None;
            registry
                .register("M002".to_string(), info_no_issue)
                .unwrap();
        }

        // Reload and verify round-trip
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        assert_eq!(registry.get("M001").unwrap().issue, Some(42));
        assert_eq!(registry.get("M002").unwrap().issue, None);
    }

    #[test]
    fn test_minion_mode_serialization() {
        // Verify MinionMode serializes to lowercase strings
        let autonomous = serde_json::to_string(&MinionMode::Autonomous).unwrap();
        assert_eq!(autonomous, r#""autonomous""#);

        let interactive = serde_json::to_string(&MinionMode::Interactive).unwrap();
        assert_eq!(interactive, r#""interactive""#);

        let stopped = serde_json::to_string(&MinionMode::Stopped).unwrap();
        assert_eq!(stopped, r#""stopped""#);

        // Verify deserialization
        let mode: MinionMode = serde_json::from_str(r#""autonomous""#).unwrap();
        assert_eq!(mode, MinionMode::Autonomous);
    }

    #[test]
    fn test_is_process_alive_with_current_process() {
        // Our own process should be alive
        let our_pid = std::process::id();
        assert!(is_process_alive(our_pid));
    }

    #[test]
    fn test_is_process_alive_with_nonexistent_pid() {
        // PID 4194304 exceeds the typical Linux/macOS PID max
        assert!(!is_process_alive(4_194_304));
    }

    #[test]
    fn test_is_process_alive_rejects_pid_above_i32_max() {
        // PIDs above i32::MAX cannot be safely passed to kill(); verify they are rejected.
        assert!(!is_process_alive(i32::MAX as u32 + 1));
        assert!(!is_process_alive(u32::MAX));
    }

    #[test]
    fn test_is_process_alive_allows_i32_max_boundary() {
        // i32::MAX is the largest PID that can be safely cast; it should not be rejected
        // by the guard. It almost certainly doesn't exist, so the result is false.
        assert!(!is_process_alive(i32::MAX as u32));
    }

    #[cfg(unix)]
    #[test]
    fn test_started_worker_does_not_replace_its_agent() {
        let mut agent = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let agent_pid = agent.id();
        let worker_pid = 4_194_304;
        let mut info = test_support::minion_info();

        // The worker recorded its agent first.
        info.pid = Some(agent_pid);
        info.pid_start_time = get_process_start_time(agent_pid);
        let recorded = info.record_started_worker(worker_pid, Some(1));
        let kept = info.pid;
        agent.kill().unwrap();
        agent.wait().unwrap();
        assert!(!recorded);
        assert_eq!(kept, Some(agent_pid));

        // A process that has ended, this one, or none doesn't count.
        for previous in [Some(agent_pid), Some(std::process::id()), None] {
            info.pid = previous;
            info.pid_start_time = previous.and_then(get_process_start_time);
            info.mode = MinionMode::Stopped;
            assert!(info.record_started_worker(worker_pid, Some(1)));
            assert_eq!(info.pid, Some(worker_pid));
            assert_eq!(info.pid_start_time, Some(1));
            assert_eq!(info.mode, MinionMode::Autonomous);
        }
    }

    #[test]
    fn test_minion_mode_default() {
        assert_eq!(MinionMode::default(), MinionMode::Stopped);
    }

    #[test]
    fn test_find_by_issue_returns_matching_minions() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info1 = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            ..test_minion_info()
        };
        let info2 = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            ..test_minion_info()
        };
        let info3 = MinionInfo {
            issue: Some(99),
            repo: "owner/repo".to_string(),
            ..test_minion_info()
        };

        registry.register("M001".to_string(), info1).unwrap();
        registry.register("M002".to_string(), info2).unwrap();
        registry.register("M003".to_string(), info3).unwrap();

        let results = registry.find_by_issue("owner/repo", 42);
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|(id, _)| id == "M001"));
        assert!(results.iter().any(|(id, _)| id == "M002"));
    }

    #[test]
    fn test_find_by_issue_no_match() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            ..test_minion_info()
        };
        registry.register("M001".to_string(), info).unwrap();

        // Different issue number
        assert!(registry.find_by_issue("owner/repo", 99).is_empty());

        // Different repo
        assert!(registry.find_by_issue("other/repo", 42).is_empty());
    }

    #[test]
    fn test_find_by_issue_excludes_archived() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let live = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            ..test_minion_info()
        };
        let archived = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            archived_at: Some(Utc::now()),
            ..test_minion_info()
        };

        registry.register("M001".to_string(), live).unwrap();
        registry.register("M002".to_string(), archived).unwrap();

        let results = registry.find_by_issue("owner/repo", 42);
        assert_eq!(results.len(), 1, "archived entries must not be returned");
        assert_eq!(results[0].0, "M001");
    }

    #[tokio::test]
    async fn test_clear_pids_on_archived_entries() {
        let temp_dir = tempdir().unwrap();
        // Initialize the global registry path so clear_pids_on_archived_entries
        // hits this temp dir rather than the real ~/.gru/state/.
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        // Re-open via with_registry by setting GRU_HOME equivalent isn't feasible
        // here without exposing internals; instead, exercise the underlying
        // logic directly.
        let mut registry = registry;

        let archived_with_pid = MinionInfo {
            issue: Some(42),
            repo: "owner/repo".to_string(),
            archived_at: Some(Utc::now()),
            pid: Some(99999),
            pid_start_time: Some(1234567890),
            ..test_minion_info()
        };
        let archived_clean = MinionInfo {
            issue: Some(43),
            repo: "owner/repo".to_string(),
            archived_at: Some(Utc::now()),
            pid: None,
            pid_start_time: None,
            ..test_minion_info()
        };
        let live_with_pid = MinionInfo {
            issue: Some(44),
            repo: "owner/repo".to_string(),
            pid: Some(99998),
            pid_start_time: Some(1234567891),
            ..test_minion_info()
        };

        registry
            .register("M001".to_string(), archived_with_pid)
            .unwrap();
        registry
            .register("M002".to_string(), archived_clean)
            .unwrap();
        registry
            .register("M003".to_string(), live_with_pid)
            .unwrap();

        // Call the production mutation core directly. `clear_pids_on_archived_entries`
        // itself talks to the global registry via `with_registry`; exercising the
        // shared `_impl` function keeps the test aligned with the real filter.
        let count = clear_pids_on_archived_entries_impl(&mut registry);
        assert_eq!(count, 1);

        // Calling again is a no-op (idempotent).
        assert_eq!(clear_pids_on_archived_entries_impl(&mut registry), 0);
        assert!(registry.get("M001").unwrap().pid.is_none());
        assert!(registry.get("M001").unwrap().pid_start_time.is_none());
        assert_eq!(registry.get("M003").unwrap().pid, Some(99998));
    }

    #[test]
    fn test_revert_wake_only_when_still_monitoring() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let mut info = test_minion_info();
        info.orchestration_phase = OrchestrationPhase::MonitoringPr;
        info.wake_reason = Some("wake".to_string());
        registry.register("M001".to_string(), info.clone()).unwrap();
        assert!(registry.revert_wake_if_monitoring("M001").unwrap());
        let got = registry.get("M001").unwrap();
        assert_eq!(got.orchestration_phase, OrchestrationPhase::Completed);
        assert!(got.wake_reason.is_none());

        // A concurrent failure is preserved.
        registry
            .update("M001", |i| {
                i.orchestration_phase = OrchestrationPhase::Failed
            })
            .unwrap();
        assert!(!registry.revert_wake_if_monitoring("M001").unwrap());
        assert_eq!(
            registry.get("M001").unwrap().orchestration_phase,
            OrchestrationPhase::Failed
        );
        // Missing entries are a no-op.
        assert!(!registry.revert_wake_if_monitoring("M999").unwrap());
    }

    #[test]
    fn test_find_by_issue_empty_registry() {
        let temp_dir = tempdir().unwrap();
        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        assert!(registry.find_by_issue("owner/repo", 42).is_empty());
    }

    #[test]
    fn test_orchestration_phase_serialization() {
        let setup = serde_json::to_string(&OrchestrationPhase::Setup).unwrap();
        assert_eq!(setup, r#""setup""#);

        let running = serde_json::to_string(&OrchestrationPhase::RunningAgent).unwrap();
        assert_eq!(running, r#""running_agent""#);

        let creating_pr = serde_json::to_string(&OrchestrationPhase::CreatingPr).unwrap();
        assert_eq!(creating_pr, r#""creating_pr""#);

        let monitoring = serde_json::to_string(&OrchestrationPhase::MonitoringPr).unwrap();
        assert_eq!(monitoring, r#""monitoring_pr""#);

        let completed = serde_json::to_string(&OrchestrationPhase::Completed).unwrap();
        assert_eq!(completed, r#""completed""#);

        let failed = serde_json::to_string(&OrchestrationPhase::Failed).unwrap();
        assert_eq!(failed, r#""failed""#);

        // Verify deserialization of both old and new names
        let phase: OrchestrationPhase = serde_json::from_str(r#""running_agent""#).unwrap();
        assert_eq!(phase, OrchestrationPhase::RunningAgent);
        let phase: OrchestrationPhase = serde_json::from_str(r#""running_claude""#).unwrap();
        assert_eq!(phase, OrchestrationPhase::RunningAgent);
    }

    #[test]
    fn test_orchestration_phase_default() {
        assert_eq!(OrchestrationPhase::default(), OrchestrationPhase::Setup);
    }

    #[test]
    fn test_orchestration_phase_persisted() {
        let temp_dir = tempdir().unwrap();

        let info = MinionInfo {
            orchestration_phase: OrchestrationPhase::RunningAgent,
            ..test_minion_info()
        };

        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            registry.register("M001".to_string(), info).unwrap();
        }

        // Reload and verify
        {
            let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let retrieved = registry.get("M001").unwrap();
            assert_eq!(
                retrieved.orchestration_phase,
                OrchestrationPhase::RunningAgent
            );
        }
    }

    #[test]
    fn test_new_fields_persisted() {
        let temp_dir = tempdir().unwrap();
        let deadline = Utc::now() + chrono::Duration::hours(1);

        let info = MinionInfo {
            timeout_deadline: Some(deadline),
            attempt_count: 3,
            no_watch: true,
            ..test_minion_info()
        };

        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            registry.register("M001".to_string(), info).unwrap();
        }

        // Reload and verify
        {
            let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let retrieved = registry.get("M001").unwrap();
            assert_eq!(retrieved.timeout_deadline.unwrap(), deadline);
            assert_eq!(retrieved.attempt_count, 3);
            assert!(retrieved.no_watch);
        }
    }

    #[test]
    fn test_orchestration_phase_is_active() {
        assert!(!OrchestrationPhase::Setup.is_active());
        assert!(!OrchestrationPhase::Waiting.is_active());
        assert!(OrchestrationPhase::RunningAgent.is_active());
        assert!(OrchestrationPhase::CreatingPr.is_active());
        assert!(OrchestrationPhase::MonitoringPr.is_active());
        assert!(!OrchestrationPhase::Completed.is_active());
        assert!(!OrchestrationPhase::Failed.is_active());
    }

    #[test]
    fn test_orchestration_phase_is_terminal() {
        assert!(!OrchestrationPhase::Setup.is_terminal());
        assert!(!OrchestrationPhase::Waiting.is_terminal());
        assert!(!OrchestrationPhase::RunningAgent.is_terminal());
        assert!(!OrchestrationPhase::CreatingPr.is_terminal());
        assert!(!OrchestrationPhase::MonitoringPr.is_terminal());
        assert!(OrchestrationPhase::Completed.is_terminal());
        assert!(OrchestrationPhase::Failed.is_terminal());
    }

    #[test]
    fn test_orchestration_phase_backwards_compat() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without orchestration_phase (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "fotoetienne/gru",
                    "issue": 42,
                    "command": "fix",
                    "prompt": "Fix issue #42",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "pr": null,
                    "session_id": "550e8400-e29b-41d4-a716-446655440000",
                    "pid": null,
                    "mode": "stopped",
                    "last_activity": "2024-01-01T00:00:00Z"
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(info.orchestration_phase, OrchestrationPhase::Setup);
    }

    #[test]
    fn test_get_process_start_time_current_process() {
        let pid = std::process::id();
        let start_time = get_process_start_time(pid);
        // On macOS/Linux, we should be able to get our own start time
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(
            start_time.is_some(),
            "Should get start time for own process"
        );
        // The start time should be positive and not in the future
        if let Some(t) = start_time {
            assert!(t > 0, "Start time should be positive: {}", t);
            assert!(
                t <= chrono::Utc::now().timestamp() + 60,
                "Start time should not be in the future: {}",
                t
            );
        }
    }

    #[test]
    fn test_get_process_start_time_nonexistent() {
        // Very high PID that doesn't exist
        let start_time = get_process_start_time(4_194_304);
        assert!(start_time.is_none());
    }

    #[test]
    fn test_is_process_alive_with_start_time_matching() {
        let pid = std::process::id();
        let start_time = get_process_start_time(pid);
        // With matching start time, should return true
        assert!(is_process_alive_with_start_time(pid, start_time));
    }

    #[test]
    fn test_is_process_alive_with_start_time_mismatched() {
        let pid = std::process::id();
        // With a start time from the distant past, should detect as recycled
        let fake_start_time = Some(1_000_000_000_i64); // ~2001
        assert!(
            !is_process_alive_with_start_time(pid, fake_start_time),
            "Should detect PID reuse when start times differ"
        );
    }

    #[test]
    fn test_is_process_alive_with_start_time_none_fallback() {
        let pid = std::process::id();
        // With no recorded start time (legacy), falls back to basic kill check
        assert!(is_process_alive_with_start_time(pid, None));
    }

    #[test]
    fn test_is_process_alive_with_start_time_dead_pid() {
        // Non-existent PID should return false regardless of start time
        assert!(!is_process_alive_with_start_time(4_194_304, None));
        assert!(!is_process_alive_with_start_time(
            4_194_304,
            Some(1_000_000)
        ));
    }

    #[test]
    fn test_minion_info_is_running() {
        let mut info = test_minion_info();
        // No PID → not running
        assert!(!info.is_running());

        // Set PID to our own process with correct start time
        let pid = std::process::id();
        info.pid = Some(pid);
        info.pid_start_time = get_process_start_time(pid);
        assert!(info.is_running());

        // Set a fake start time → PID reuse detected → not running
        info.pid_start_time = Some(1_000_000_000);
        assert!(!info.is_running());
    }

    #[test]
    fn test_survivors_of_a_stop_count_as_running() {
        let own = std::process::id();
        let start_time = get_process_start_time(own);
        let mut info = test_minion_info();
        info.pid = Some(4_194_304);
        info.pid_start_time = Some(1);
        assert!(!info.is_running());

        let mut survivor = StopSurvivor {
            pid: own,
            start_time,
            started: None,
        };
        info.stop_survivors = vec![survivor.clone()];
        assert_eq!(info.is_running(), start_time.is_some());
        // The PID was reused, or nothing shows that it wasn't.
        for other in [Some(1), None] {
            survivor.start_time = other;
            info.stop_survivors = vec![survivor.clone()];
            assert!(!info.is_running());
        }
    }

    #[test]
    fn test_minion_info_clear_pid() {
        let mut info = test_minion_info();
        info.pid = Some(12345);
        info.pid_start_time = Some(1_700_000_000);

        info.clear_pid();
        assert_eq!(info.pid, None);
        assert_eq!(info.pid_start_time, None);
    }

    #[test]
    fn test_pid_start_time_backwards_compat() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without pid_start_time (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "owner/repo",
                    "issue": 42,
                    "command": "do",
                    "prompt": "Fix issue",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "session_id": "abc-123",
                    "pid": 12345,
                    "mode": "autonomous"
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert_eq!(info.pid, Some(12345));
        // pid_start_time should default to None for old entries
        assert_eq!(info.pid_start_time, None);
    }

    #[test]
    fn test_pr_merged_defaults_false_for_old_entries() {
        let info = MinionInfo {
            pr_merged: true,
            ..test_support::minion_info()
        };
        let mut v = serde_json::to_value(&info).unwrap();
        assert_eq!(v["pr_merged"], true);
        v.as_object_mut().unwrap().remove("pr_merged");
        let back: MinionInfo = serde_json::from_value(v).unwrap();
        assert!(!back.pr_merged);
    }

    #[test]
    fn test_last_review_check_time_defaults_to_none_for_old_entries() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without last_review_check_time (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "owner/repo",
                    "issue": 42,
                    "command": "do",
                    "prompt": "Fix issue",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "session_id": "abc-123",
                    "mode": "autonomous"
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        // last_review_check_time should default to None for old entries
        assert_eq!(info.last_review_check_time, None);
        // Callers should fall back to started_at when this field is None
        let baseline = info.last_review_check_time.unwrap_or(info.started_at);
        assert_eq!(baseline, info.started_at);
    }

    #[test]
    fn test_pending_review_sha_defaults_to_none_for_old_entries() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without pending_review_sha (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "owner/repo",
                    "issue": 42,
                    "command": "do",
                    "prompt": "Fix issue",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "session_id": "abc-123",
                    "mode": "autonomous"
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        // pending_review_sha should default to None for old entries
        assert_eq!(info.pending_review_sha, None);
    }

    fn test_quota_target() -> QuotaTarget {
        crate::agent_registry::quota_target("claude", None)
    }

    #[test]
    fn test_current_quota_target_follows_the_recorded_profile() {
        let config: crate::config::LabConfig = toml::from_str(
            "[agent.profiles.work]\nbackend = \"claude\"\nbinary = \"claude-work\"\n\
             model = \"opus\"\n",
        )
        .unwrap();
        let mut info = test_minion_info();
        info.agent_name = "claude".to_string();
        assert_eq!(
            info.current_quota_target(Some(&config)),
            test_quota_target()
        );
        info.agent_profile = Some("work".to_string());
        let target = info.current_quota_target(Some(&config));
        assert_eq!(target.binary, "claude-work");
        assert_eq!(target.model.as_deref(), Some("opus"));
        // A deleted profile falls back to the backend, as a resume does.
        info.agent_profile = Some("gone".to_string());
        assert_eq!(
            info.current_quota_target(Some(&config)),
            test_quota_target()
        );
    }

    #[test]
    fn test_quota_pause_end_follows_shared_extension() {
        let now = Utc::now();
        let mut info = test_minion_info();
        let extended = now + chrono::Duration::days(4);
        // Not paused: a shared pause on its backend doesn't matter.
        assert_eq!(info.quota_pause_end_with(|_| Some(extended)), None);

        info.quota_paused_until = Some(now + chrono::Duration::hours(1));
        // An entry from an older version doesn't say what it waits for.
        assert_eq!(
            info.quota_pause_end_with(|_| Some(extended)),
            info.quota_paused_until
        );
        info.quota_targets = vec![test_quota_target()];
        // A peer extended the backend's pause to four days.
        assert_eq!(
            info.quota_pause_end_with(|_| Some(extended)),
            Some(extended)
        );
        // The shared pause expired or is shorter: the recorded one stands.
        assert_eq!(info.quota_pause_end_with(|_| None), info.quota_paused_until);
        // A recorded pause that already ended ignores a newer shared pause.
        let ended = now - chrono::Duration::hours(3);
        let mut old = info.clone();
        old.quota_paused_until = Some(ended);
        assert_eq!(old.quota_pause_end_with(|_| Some(extended)), Some(ended));
        // The TTL runs from the extended reset.
        let stale = now - chrono::Duration::hours(30);
        assert!(!ttl_expired(
            stale,
            info.quota_pause_end_with(|_| Some(extended)),
            now + chrono::Duration::days(2),
            chrono::Duration::hours(24)
        ));
    }

    #[test]
    fn test_quota_pause_end_follows_every_target() {
        let now = Utc::now();
        let hours = |n| now + chrono::Duration::hours(n);
        let agent = test_quota_target();
        let judge = crate::agent_registry::quota_target("codex", None);
        let mut info = test_minion_info();
        info.record_quota_exit(hours(2), vec![agent.clone(), judge.clone()]);
        // The judge's pause ended last when recorded; then the agent's was
        // extended past it.
        let shared = |t: &QuotaTarget| Some(if *t == agent { hours(4) } else { hours(2) });
        assert_eq!(info.quota_pause_end_with(shared), Some(hours(4)));
        let json = serde_json::to_string(&info).unwrap();
        let reloaded: MinionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded.quota_targets, vec![agent, judge]);
    }

    #[test]
    fn test_resume_from_waiting_is_not_an_attempt() {
        let mut info = test_minion_info();
        info.set_phase(OrchestrationPhase::Waiting);
        info.record_resume_attempt();
        assert_eq!(info.attempt_count, 0);
        info.set_phase(OrchestrationPhase::RunningAgent);
        info.record_resume_attempt();
        assert_eq!(info.attempt_count, 1);
    }

    #[test]
    fn test_questions_left() {
        let mut info = test_minion_info();
        assert_eq!(info.questions_left(), 3);
        info.questions_asked = 2;
        assert_eq!(info.questions_left(), 1);
        info.questions_asked = 3;
        assert_eq!(info.questions_left(), 0);
        info.questions_asked = 0;
        info.no_questions = true;
        assert_eq!(info.questions_left(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_ttl_does_not_archive_waiting_minion() {
        let test = "minion_registry::tests::test_ttl_does_not_archive_waiting_minion";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }
        with_registry(|reg| {
            for (id, phase) in [
                ("M001", OrchestrationPhase::Waiting),
                ("M002", OrchestrationPhase::RunningAgent),
            ] {
                let info = MinionInfo {
                    orchestration_phase: phase,
                    last_activity: Utc::now() - chrono::Duration::hours(48),
                    ..test_support::minion_info()
                };
                reg.register(id.to_string(), info)?;
            }
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(auto_archive_stopped_minions(24).await.unwrap(), 1);
        let waiting = with_registry(|reg| Ok(reg.get("M001").cloned().unwrap()))
            .await
            .unwrap();
        assert_eq!(waiting.archived_at, None);
    }

    #[test]
    fn test_ttl_expired_waits_for_quota_pause_to_end() {
        let ttl = chrono::Duration::hours(24);
        let now = Utc::now();
        let stale = now - chrono::Duration::hours(30);
        assert!(ttl_expired(stale, None, now, ttl));
        // Paused for a weekly limit that resets in two days.
        assert!(!ttl_expired(
            stale,
            Some(now + chrono::Duration::days(2)),
            now,
            ttl
        ));
        // Just after the reset, the Minion still gets a full TTL to resume.
        assert!(!ttl_expired(
            stale,
            Some(now - chrono::Duration::hours(1)),
            now,
            ttl
        ));
        // A pause that ended long ago no longer protects it.
        assert!(ttl_expired(
            stale - chrono::Duration::days(3),
            Some(now - chrono::Duration::hours(25)),
            now,
            ttl
        ));
    }

    #[test]
    fn test_persist_quota_extensions_keeps_extended_deadline() {
        let temp_dir = tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(temp_dir.path().join("gru")).unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let now = Utc::now();
        let mut paused = test_minion_info();
        paused.quota_paused_until = Some(now + chrono::Duration::hours(1));
        let target = test_quota_target();
        paused.quota_targets = vec![target.clone()];
        registry.register("M001".to_string(), paused).unwrap();
        registry
            .register("M002".to_string(), test_minion_info())
            .unwrap();

        // A peer extends the backend's pause to four days.
        let extended = now + chrono::Duration::days(4);
        crate::agent_quota::record_pause(&target, extended, "weekly limit");
        persist_quota_extensions(&mut registry).unwrap();

        let recorded = registry.get("M001").unwrap().quota_paused_until.unwrap();
        assert_eq!(recorded.timestamp(), extended.timestamp());
        // Minions that weren't paused stay unpaused.
        assert_eq!(registry.get("M002").unwrap().quota_paused_until, None);
    }

    #[test]
    fn test_extend_quota_pauses_only_extends_recorded_pauses() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let now = Utc::now();
        for id in ["M001", "M002", "M003"] {
            let mut info = test_minion_info();
            if id != "M003" {
                info.quota_paused_until = Some(now + chrono::Duration::hours(1));
            }
            registry.register(id.to_string(), info).unwrap();
        }
        let later = now + chrono::Duration::days(2);
        let earlier = now + chrono::Duration::minutes(5);
        let changed = registry
            .extend_quota_pauses(&[
                ("M001".to_string(), later),
                // Never shortens a pause.
                ("M002".to_string(), earlier),
                // Not paused, so nothing to extend.
                ("M003".to_string(), later),
                ("M999".to_string(), later),
            ])
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            registry.get("M001").unwrap().quota_paused_until,
            Some(later)
        );
        assert_eq!(
            registry.get("M002").unwrap().quota_paused_until,
            Some(now + chrono::Duration::hours(1))
        );
        assert_eq!(registry.get("M003").unwrap().quota_paused_until, None);
        // Persisted by the single save. The registry holds the file lock
        // while it lives.
        drop(registry);
        let reloaded = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        assert_eq!(
            reloaded.get("M001").unwrap().quota_paused_until,
            Some(later)
        );
    }

    #[test]
    fn test_archive_batch() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        // Register three minions: two stopped, one running
        let mut stopped1 = test_minion_info();
        stopped1.mode = MinionMode::Stopped;
        let mut stopped2 = test_minion_info();
        stopped2.mode = MinionMode::Stopped;
        let running = test_minion_info(); // default is Autonomous

        registry.register("M001".to_string(), stopped1).unwrap();
        registry.register("M002".to_string(), stopped2).unwrap();
        registry.register("M003".to_string(), running).unwrap();

        let now = Utc::now();
        let ids = vec![
            "M001".to_string(),
            "M002".to_string(),
            "M003".to_string(), // not stopped — should be skipped
            "M999".to_string(), // doesn't exist — should be skipped
        ];

        let count = registry.archive_batch(&ids, now).unwrap();
        assert_eq!(count, 2);

        // Verify archived entries have timestamp
        assert_eq!(registry.get("M001").unwrap().archived_at, Some(now));
        assert_eq!(registry.get("M002").unwrap().archived_at, Some(now));
        // Running minion should NOT be archived
        assert_eq!(registry.get("M003").unwrap().archived_at, None);

        // Calling again should be a no-op (already archived)
        let count2 = registry.archive_batch(&ids, now).unwrap();
        assert_eq!(count2, 0);
    }

    #[test]
    fn test_archived_at_defaults_to_none() {
        let info = test_minion_info();
        assert!(info.archived_at.is_none());
    }

    #[test]
    fn test_archived_at_persisted() {
        let temp_dir = tempdir().unwrap();
        let archived_time = Utc::now();

        let info = MinionInfo {
            archived_at: Some(archived_time),
            ..test_minion_info()
        };

        {
            let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            registry.register("M001".to_string(), info).unwrap();
        }

        // Reload and verify
        {
            let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
            let retrieved = registry.get("M001").unwrap();
            assert_eq!(retrieved.archived_at.unwrap(), archived_time);
        }
    }

    #[test]
    fn test_archived_at_backwards_compat() {
        let temp_dir = tempdir().unwrap();
        let registry_path = temp_dir.path().join("minions.json");

        // Write a registry JSON without archived_at (simulating old format)
        let old_json = r#"{
            "minions": {
                "M001": {
                    "repo": "owner/repo",
                    "issue": 42,
                    "command": "do",
                    "prompt": "Fix issue",
                    "started_at": "2024-01-01T00:00:00Z",
                    "branch": "minion/issue-42-M001",
                    "worktree": "/tmp/test",
                    "status": "active",
                    "session_id": "abc-123",
                    "mode": "stopped"
                }
            }
        }"#;
        fs::write(&registry_path, old_json).unwrap();

        let registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = registry.get("M001").unwrap();
        assert!(info.archived_at.is_none());
    }

    #[test]
    fn test_archived_at_set_via_update() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();

        let info = MinionInfo {
            mode: MinionMode::Stopped,
            ..test_minion_info()
        };
        registry.register("M001".to_string(), info).unwrap();

        // Archive the minion
        registry
            .update("M001", |info| {
                info.archived_at = Some(Utc::now());
            })
            .unwrap();

        let updated = registry.get("M001").unwrap();
        assert!(updated.archived_at.is_some());
    }

    // --- Backend-assigned session ID tracking ---

    #[test]
    fn test_session_established_serde_default_is_none() {
        let mut value = serde_json::to_value(test_minion_info()).unwrap();
        value.as_object_mut().unwrap().remove("session_established");
        let info: MinionInfo = serde_json::from_value(value).unwrap();
        assert_eq!(info.session_established, None);
    }

    #[test]
    fn test_session_established_roundtrip() {
        let mut info = test_minion_info();
        info.session_established = Some(false);
        let json = serde_json::to_string(&info).unwrap();
        let back: MinionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.session_established, Some(false));
    }

    #[test]
    fn test_is_session_established_preassigned_backend() {
        // Claude/Codex/Pi: legacy `None` entries stay resumable.
        let backend = crate::agent::test_support::ScriptBackend::new("", false);
        assert!(is_session_established(&backend, None));
        assert!(is_session_established(&backend, Some(true)));
        assert!(!is_session_established(&backend, Some(false)));
        assert_eq!(initial_session_established(&backend), None);
    }

    #[test]
    fn test_is_session_established_backend_assigned() {
        // Backends that assign their own ID: only an explicitly captured ID
        // counts, so pre-capture `None` entries (synthetic UUIDs) don't.
        let backend = crate::agent::test_support::ScriptBackend::new("", true);
        assert!(!is_session_established(&backend, None));
        assert!(!is_session_established(&backend, Some(false)));
        assert!(is_session_established(&backend, Some(true)));
        assert_eq!(initial_session_established(&backend), Some(false));
    }

    #[test]
    fn test_apply_captured_session_id_persists_id_and_flag() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let mut info = test_minion_info();
        info.session_established = Some(false);
        registry.register("M001".to_string(), info).unwrap();

        let real_id = uuid::Uuid::new_v4().to_string();
        apply_captured_session_id(&mut registry, "M001", &real_id).unwrap();

        // Reload from disk to confirm the write was saved (release the lock first).
        drop(registry);
        let reloaded = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let stored = reloaded.get("M001").unwrap();
        assert_eq!(stored.session_id, real_id);
        assert_eq!(stored.session_established, Some(true));
    }

    #[test]
    fn test_apply_captured_session_id_rejects_non_uuid() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let info = test_minion_info();
        let original_id = info.session_id.clone();
        registry.register("M001".to_string(), info).unwrap();

        assert!(apply_captured_session_id(&mut registry, "M001", "not-a-uuid").is_err());
        let stored = registry.get("M001").unwrap();
        assert_eq!(stored.session_id, original_id);
        assert_eq!(stored.session_established, None);
    }

    #[test]
    fn test_apply_captured_session_id_errors_for_unknown_minion() {
        let temp_dir = tempdir().unwrap();
        let mut registry = MinionRegistry::load(Some(temp_dir.path())).unwrap();
        let sid = uuid::Uuid::new_v4().to_string();
        assert!(apply_captured_session_id(&mut registry, "M404", &sid).is_err());
    }
}
