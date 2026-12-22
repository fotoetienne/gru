use super::types::{ExistingMinionCheck, IssueContext, IssueDetails};
use crate::config::HostRegistry;
use crate::minion_lock::LockState;
use crate::minion_registry::{with_registry, MinionInfo, MinionMode};
use crate::url_utils::parse_issue_info;
use anyhow::{Context, Result};

/// Resolves an issue argument into validated context.
///
/// Parses the issue string and fetches issue details via gh CLI.
/// Note: Does NOT claim the issue — that happens after worktree setup to avoid
/// marking issues as in-progress when setup fails.
/// Note: Existing minion check is done in `handle_fix` to support resume logic.
pub(crate) async fn resolve_issue(
    issue: &str,
    host_registry: &HostRegistry,
) -> Result<IssueContext> {
    let (owner, repo, issue_num_str, host) = parse_issue_info(issue, host_registry).await?;
    let issue_num: u64 = issue_num_str
        .parse()
        .context("Failed to parse issue number")?;

    // Fetch issue details via CLI
    let details = fetch_issue_details(&owner, &repo, &host, issue_num).await;

    Ok(IssueContext {
        owner,
        repo,
        host,
        issue_num: Some(issue_num),
        details,
    })
}

/// Checks if there are existing minions working on this issue.
///
/// Returns `Resumable` when a stopped minion is found (for auto-resume),
/// `AlreadyRunning` when a running minion is found (with suggestions printed),
/// or `None` when no minions exist.
pub(super) async fn check_existing_minions(
    owner: &str,
    repo: &str,
    issue_num: Option<u64>,
) -> Result<ExistingMinionCheck> {
    let Some(issue_num) = issue_num else {
        return Ok(ExistingMinionCheck::None);
    };
    let repo_for_check = crate::github::repo_slug(owner, repo);
    // `gru clean` may be deleting (or about to skip) one of this issue's
    // Minions. A cleanup claim doesn't guarantee deletion, so starting fresh
    // could leave two live Minions for the issue. Wait for cleanup to finish
    // and re-evaluate. Waiting (rather than failing) keeps Lab from charging a
    // cleanup delay against its failure budget; the claim is a kernel flock, so
    // it is released if `gru clean` dies.
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let repo_for_check = repo_for_check.clone();
        let existing =
            with_registry(move |registry| Ok(registry.find_by_issue(&repo_for_check, issue_num)))
                .await?;
        // One probe per entry, shared by the pending check and the evaluation.
        let states: std::collections::HashMap<String, LockState> = existing
            .iter()
            .map(|(id, _)| (id.clone(), crate::minion_lock::lock_state(id)))
            .collect();
        if !cleanup_pending(&existing, &states) {
            return Ok(evaluate_with_own_pid(
                owner,
                repo,
                issue_num,
                existing,
                &|id| states.get(id).copied().unwrap_or(LockState::Free),
                Some(std::process::id()),
            ));
        }
        if attempt == 1 {
            eprintln!("⏳ `gru clean` is working on a Minion for this issue; waiting...");
        } else if attempt % 60 == 1 {
            // Every ~30s so a hung (alive but stuck) `gru clean` is visible.
            eprintln!(
                "⏳ Still waiting for `gru clean` to finish with a Minion for this issue \
                 ({}s so far)...",
                attempt / 2
            );
        }
        tokio::time::sleep(CLEANUP_WAIT_INTERVAL).await;
    }
}

const CLEANUP_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether any non-terminal entry is currently claimed by `gru clean`.
fn cleanup_pending(
    existing: &[(String, MinionInfo)],
    states: &std::collections::HashMap<String, LockState>,
) -> bool {
    existing.iter().any(|(id, info)| {
        !info.orchestration_phase.is_terminal() && states.get(id) == Some(&LockState::Cleanup)
    })
}

/// Pure core of [`check_existing_minions`], extracted so it can be unit-tested
/// without a live registry.
#[cfg(test)]
fn evaluate_existing_minions(
    owner: &str,
    repo: &str,
    issue_num: u64,
    existing: Vec<(String, MinionInfo)>,
    lock_state: &dyn Fn(&str) -> LockState,
) -> ExistingMinionCheck {
    evaluate_with_own_pid(owner, repo, issue_num, existing, lock_state, None)
}

/// `own_pid` is the calling launcher's PID; Lab stamps it onto existing
/// entries, so it must not count as a live owner.
fn evaluate_with_own_pid(
    owner: &str,
    repo: &str,
    issue_num: u64,
    mut existing: Vec<(String, MinionInfo)>,
    lock_state: &dyn Fn(&str) -> LockState,
    own_pid: Option<u32>,
) -> ExistingMinionCheck {
    if existing.is_empty() {
        return ExistingMinionCheck::None;
    }

    // On macOS and Linux, `get_process_start_time` returns `Some`, so we can
    // validate that the live PID actually belongs to the recorded process.
    // On other platforms the start time is always `None`, so we fall back to
    // the plain `is_running()` check to avoid ignoring all running minions.
    //
    // Terminal entries (Failed/Completed) are intentionally excluded.
    // try_spawn_for_issue now skips terminal rows when stamping the new
    // gru-do child PID onto existing registry entries, but terminal rows may
    // still carry a spurious live PID from older versions or manual/corrupt
    // registry state. Without this guard a Failed minion could appear
    // "AlreadyRunning" because an unrelated live PID is sitting on it,
    // causing EXIT_ALREADY_RUNNING and a thrash loop (issue #879).
    //
    // A held per-minion lock owned by a launcher/worker/resume/attach counts
    // as running (issue #977): between worktree setup and the worker's PID
    // being recorded the registry shows `pid: None`, but the lock is held.
    // Without this a second `gru do` would auto-resume the half-started
    // Minion. A lock held by `gru clean` (tagged in the lockfile) is not a live
    // owner: it must not look like one, or Lab would leave the issue in
    // progress with no worker.
    //
    // Probe each entry's lock exactly once and reuse the snapshot for sorting,
    // the running check and the resumable search. Re-probing could see `Free`
    // then `Owner` (a resume starting between the checks) and wrongly allow a
    // second Minion for the same issue.
    let states: std::collections::HashMap<String, LockState> = existing
        .iter()
        .map(|(id, _)| (id.clone(), lock_state(id)))
        .collect();
    let state_of = |id: &str| states.get(id).copied().unwrap_or(LockState::Free);
    let lock_live = |id: &str| state_of(id) == LockState::Owner;
    // A cleanup claim is never "running", even if the recorded PID is live
    // (Lab stamps the new launcher's PID onto non-terminal entries).
    let is_validated_running = |id: &str, info: &MinionInfo| {
        !info.orchestration_phase.is_terminal()
            && state_of(id) != LockState::Cleanup
            && ((info.is_validated_running()
                // Lab stamps the launcher's own PID onto existing entries; it
                // is not an owner of the Minion.
                && (own_pid.is_none() || info.pid != own_pid))
                || lock_live(id))
    };

    // Sort deterministically: validated-running Minions first, then by most recent
    // start time. Use the same predicate as `any_running` below so the sort order
    // is consistent with what triggers the AlreadyRunning path.
    existing.sort_by(|a, b| {
        is_validated_running(&b.0, &b.1)
            .cmp(&is_validated_running(&a.0, &a.1))
            .then_with(|| b.1.last_activity.cmp(&a.1.last_activity))
    });

    // Check if any minion is actually running.
    let any_running = existing
        .iter()
        .any(|(id, info)| is_validated_running(id, info));

    if any_running {
        // Only show non-terminal entries in the error output — terminal ones
        // were excluded from any_running and would just confuse the operator.
        let non_terminal: Vec<_> = existing
            .iter()
            .filter(|(_, info)| !info.orchestration_phase.is_terminal())
            .collect();
        eprintln!(
            "Error: {} existing Minion(s) found for issue {}:\n",
            non_terminal.len(),
            issue_num
        );

        for (minion_id, info) in &non_terminal {
            let actually_running = info.is_running() || lock_live(minion_id);
            let status_msg = if actually_running {
                match info.mode {
                    MinionMode::Autonomous => "running (autonomous)",
                    MinionMode::Interactive => "running (interactive)",
                    MinionMode::Stopped => "running",
                }
            } else {
                "stopped"
            };
            eprintln!("  {} - status: {}", minion_id, status_msg);
        }

        let (best_id, _) = non_terminal.first().unwrap();
        eprintln!("\nOptions:");
        eprintln!("  - Attach interactively: gru attach {}", best_id);
        eprintln!(
            "  - Create new session:   gru do https://github.com/{}/{}/issues/{} --force-new",
            owner, repo, issue_num
        );

        return ExistingMinionCheck::AlreadyRunning;
    }

    // All minions are stopped - find the best candidate for resume.
    // Look for one that isn't in a terminal state and whose worktree still exists.
    // Note: Setup-phase minions without a live process may match here if their
    // worktree exists (since Setup is not terminal). In practice, stale Setup
    // entries rarely have worktrees — Lab's prune_stale_entries cleans them up.
    // A minion whose lock is held by cleanup must not be resumed.
    // Managed checkouts that `gru clean` removed (leaving the metadata dir and
    // registry entry) are skipped too, so reruns start fresh instead of
    // selecting the same broken Minion every time.
    let resumable = existing.iter().find(|(id, info)| {
        !info.orchestration_phase.is_terminal()
            && info.has_resumable_dir()
            && state_of(id) == LockState::Free
    });

    if let Some((minion_id, info)) = resumable {
        return ExistingMinionCheck::Resumable(minion_id.clone(), Box::new(info.clone()));
    }

    // No running and no resumable minions — allow a fresh attempt. This covers
    // both all-terminal minions (Failed/Completed) and non-terminal ones whose
    // worktrees no longer exist. Lab can automatically retry without --force-new.
    ExistingMinionCheck::None
}

/// Claims an issue by adding the in-progress label via CLI.
///
/// Fetches current labels first to detect race conditions (another minion
/// already claimed the issue). Returns silently on errors since claiming
/// is fire-and-forget.
pub(super) async fn claim_issue(host: &str, owner: &str, repo: &str, issue_num: Option<u64>) {
    let Some(issue_num) = issue_num else {
        return;
    };
    // Check current labels to detect race conditions
    match crate::github::get_issue_via_cli(owner, repo, host, issue_num).await {
        Ok(info) => {
            // A fresh start on an issue whose earlier Minion asked a question.
            if info.labels.iter().any(|l| l.name == crate::labels::WAITING) {
                if let Err(e) =
                    crate::github::mark_issue_resumed_via_cli(host, owner, repo, issue_num).await
                {
                    log::warn!(
                        "⚠️  Failed to remove '{}' from issue #{issue_num}: {e:#}",
                        crate::labels::WAITING
                    );
                }
            }
            let has_in_progress = info
                .labels
                .iter()
                .any(|l| l.name == crate::labels::IN_PROGRESS);
            if has_in_progress {
                log::warn!(
                    "⚠️  Issue #{} is already claimed by another Minion",
                    issue_num
                );
                log::warn!("   This may indicate a race condition or multiple gru instances.");
                log::warn!("   Continuing anyway; will proceed to create or reuse a worktree...");
                return;
            }
        }
        Err(e) => {
            log::warn!("⚠️  Failed to check issue labels: {:#}", e);
            log::warn!("   Proceeding with claim attempt anyway...");
        }
    }

    match crate::github::claim_issue_via_cli(host, owner, repo, issue_num, crate::labels::TODO)
        .await
    {
        Ok(()) => {
            println!(
                "🏷️  Added '{}' label to issue #{}",
                crate::labels::IN_PROGRESS,
                issue_num
            );
        }
        Err(e) => {
            log::warn!("⚠️  Failed to add label to issue: {:#}", e);
            log::warn!("   Continuing anyway...");
        }
    }
}

/// Fetches issue details from GitHub using the gh CLI.
pub(crate) async fn fetch_issue_details(
    owner: &str,
    repo: &str,
    host: &str,
    issue_num: u64,
) -> Option<IssueDetails> {
    match crate::github::get_issue_via_cli(owner, repo, host, issue_num).await {
        Ok(info) => {
            let labels = info.labels.into_iter().map(|l| l.name).collect();
            Some(IssueDetails {
                title: info.title,
                body: info.body.unwrap_or_default(),
                labels,
            })
        }
        Err(e) => {
            eprintln!("⚠️  Failed to fetch issue details via CLI: {}", e);
            eprintln!("   Fix authentication with: gh auth login");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minion_registry::{get_process_start_time, MinionMode, OrchestrationPhase};
    use chrono::Utc;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn make_info(phase: OrchestrationPhase, pid: Option<u32>, worktree: PathBuf) -> MinionInfo {
        let now = Utc::now();
        MinionInfo {
            repo: "owner/repo".to_string(),
            issue: Some(329),
            command: "do".to_string(),
            prompt: "/do 329".to_string(),
            started_at: now,
            branch: "minion/issue-329-M1ku".to_string(),
            worktree,
            status: "active".to_string(),
            pr: None,
            session_id: uuid::Uuid::new_v4().to_string(),
            pid,
            pid_start_time: pid.and_then(get_process_start_time),
            mode: if pid.is_some() {
                MinionMode::Autonomous
            } else {
                MinionMode::Stopped
            },
            last_activity: now,
            orchestration_phase: phase,
            token_usage: None,
            agent_name: "claude".to_string(),
            agent_profile: None,
            timeout_deadline: None,
            attempt_count: 1,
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

    /// A half-started minion (no PID yet, registered Autonomous) whose lock is
    /// held must be reported as AlreadyRunning, not Resumable (issue #977).
    #[test]
    fn locked_minion_without_pid_is_already_running() {
        let tmp = tempdir().unwrap();
        let mut info = make_info(OrchestrationPhase::Setup, None, tmp.path().to_path_buf());
        info.mode = MinionMode::Autonomous;

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Owner
            });

        assert!(
            matches!(result, ExistingMinionCheck::AlreadyRunning),
            "locked minion must be AlreadyRunning, got: {:?}",
            result
        );
    }

    /// `gru clean` locks a *Stopped* minion while deleting it. That is neither a
    /// live owner (AlreadyRunning) nor resumable; a fresh start is allowed.
    #[test]
    fn locked_stopped_minion_is_neither_running_nor_resumable() {
        let tmp = tempdir().unwrap();
        let info = make_info(
            OrchestrationPhase::RunningAgent,
            None,
            tmp.path().to_path_buf(),
        );

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Cleanup
            });

        assert!(
            matches!(result, ExistingMinionCheck::None),
            "got: {:?}",
            result
        );
    }

    /// `gru resume` holds the lock while the registry still says Stopped; that
    /// is a live owner, so a concurrent `gru do` must not start a second Minion.
    #[test]
    fn locked_stopped_minion_owned_by_resume_is_already_running() {
        let tmp = tempdir().unwrap();
        let info = make_info(
            OrchestrationPhase::RunningAgent,
            None,
            tmp.path().to_path_buf(),
        );
        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Owner
            });
        assert!(
            matches!(result, ExistingMinionCheck::AlreadyRunning),
            "got: {:?}",
            result
        );
    }

    /// Cleanup can lock an Autonomous entry whose PID is dead; that is not a
    /// live owner.
    #[test]
    fn cleanup_lock_on_autonomous_dead_pid_is_not_running() {
        let tmp = tempdir().unwrap();
        let mut info = make_info(
            OrchestrationPhase::RunningAgent,
            None,
            tmp.path().to_path_buf(),
        );
        info.mode = MinionMode::Autonomous;
        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Cleanup
            });
        assert!(
            matches!(result, ExistingMinionCheck::None),
            "got: {:?}",
            result
        );
    }

    /// The lock is probed once per entry; a later flip from Free to Owner (a
    /// resume starting mid-evaluation) must not yield an inconsistent answer.
    #[test]
    fn lock_state_is_snapshotted_once_per_entry() {
        let tmp = tempdir().unwrap();
        let info = make_info(
            OrchestrationPhase::RunningAgent,
            None,
            tmp.path().to_path_buf(),
        );
        let calls = std::cell::Cell::new(0);
        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    LockState::Free
                } else {
                    LockState::Owner
                }
            });
        assert_eq!(calls.get(), 1, "probe must run once per entry");
        assert!(
            matches!(result, ExistingMinionCheck::Resumable(..)),
            "got: {:?}",
            result
        );
    }

    /// A cleanup claim on an entry with a live PID is not a running Minion.
    #[test]
    fn cleanup_lock_with_live_pid_is_not_running() {
        let tmp = tempdir().unwrap();
        let info = make_info(
            OrchestrationPhase::RunningAgent,
            Some(std::process::id()),
            tmp.path().to_path_buf(),
        );
        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Cleanup
            });
        assert!(
            !matches!(result, ExistingMinionCheck::AlreadyRunning),
            "got: {:?}",
            result
        );
    }

    #[test]
    fn cleanup_pending_only_for_non_terminal_cleanup_entries() {
        let tmp = tempdir().unwrap();
        let live = make_info(OrchestrationPhase::RunningAgent, None, tmp.path().into());
        let done = make_info(OrchestrationPhase::Completed, None, tmp.path().into());
        let mut states = std::collections::HashMap::new();
        states.insert("A".to_string(), LockState::Cleanup);
        assert!(cleanup_pending(&[("A".into(), live.clone())], &states));
        assert!(!cleanup_pending(&[("A".into(), done)], &states));
        states.insert("A".to_string(), LockState::Owner);
        assert!(!cleanup_pending(&[("A".into(), live)], &states));
    }

    /// After cleanup releases its claim without deleting the entry, Lab's
    /// stamp of the launcher's own PID must not look like a live owner.
    #[test]
    fn launchers_own_pid_is_not_a_running_owner() {
        let tmp = tempdir().unwrap();
        let info = make_info(
            OrchestrationPhase::RunningAgent,
            Some(std::process::id()),
            tmp.path().to_path_buf(),
        );
        let result = evaluate_with_own_pid(
            "owner",
            "repo",
            329,
            vec![("M1ku".into(), info)],
            &|_| LockState::Free,
            Some(std::process::id()),
        );
        assert!(
            matches!(result, ExistingMinionCheck::Resumable(..)),
            "got: {:?}",
            result
        );
    }

    /// A Failed minion with a live PID (from lab's spurious PID stamp) must not
    /// block a fresh start. Without the is_terminal() guard this would return
    /// AlreadyRunning, causing EXIT_ALREADY_RUNNING and a thrash loop (#879).
    #[test]
    fn failed_minion_with_live_pid_returns_none() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        // Simulate lab stamping the new gru-do child PID onto the terminal entry.
        let live_pid = std::process::id();
        let info = make_info(OrchestrationPhase::Failed, Some(live_pid), worktree);

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Free
            });

        assert!(
            matches!(result, ExistingMinionCheck::None),
            "Failed minion with live PID must not block a fresh start, got: {:?}",
            result
        );
    }

    /// A Failed minion with no PID and an existing worktree must also return None
    /// (not Resumable), so a fresh minion ID is allocated.
    #[test]
    fn failed_minion_no_pid_with_worktree_returns_none() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        let info = make_info(OrchestrationPhase::Failed, None, worktree);

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Free
            });

        assert!(
            matches!(result, ExistingMinionCheck::None),
            "Failed minion must not be returned as Resumable, got: {:?}",
            result
        );
    }

    /// A Completed minion with a live PID must also be excluded from AlreadyRunning.
    #[test]
    fn completed_minion_with_live_pid_returns_none() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        let live_pid = std::process::id();
        let info = make_info(OrchestrationPhase::Completed, Some(live_pid), worktree);

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Free
            });

        assert!(
            matches!(result, ExistingMinionCheck::None),
            "Completed minion with live PID must not block a fresh start, got: {:?}",
            result
        );
    }

    /// A non-terminal minion with a live PID and existing worktree must still
    /// report AlreadyRunning (unchanged behavior for genuinely active minions).
    #[test]
    fn active_minion_with_live_pid_returns_already_running() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        let live_pid = std::process::id();
        let info = make_info(OrchestrationPhase::RunningAgent, Some(live_pid), worktree);

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Free
            });

        assert!(
            matches!(result, ExistingMinionCheck::AlreadyRunning),
            "Active minion with live PID must be detected as AlreadyRunning, got: {:?}",
            result
        );
    }

    /// A non-terminal stopped minion with an existing worktree must be Resumable.
    #[test]
    fn stopped_non_terminal_minion_with_worktree_is_resumable() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        let info = make_info(OrchestrationPhase::RunningAgent, None, worktree);

        let result =
            evaluate_existing_minions("owner", "repo", 329, vec![("M1ku".into(), info)], &|_| {
                LockState::Free
            });

        assert!(
            matches!(result, ExistingMinionCheck::Resumable(ref id, _) if id == "M1ku"),
            "Stopped non-terminal minion with worktree must be Resumable, got: {:?}",
            result
        );
    }

    /// A Failed minion with live PID alongside a genuinely active non-terminal
    /// minion must still surface AlreadyRunning — the terminal entry must not
    /// suppress detection of the real running minion.
    #[test]
    fn active_minion_not_suppressed_by_failed_sibling_with_live_pid() {
        let tmp = tempdir().unwrap();
        let worktree = tmp.path().to_path_buf();
        let live_pid = std::process::id();
        let failed = make_info(OrchestrationPhase::Failed, Some(live_pid), worktree.clone());
        let active = make_info(OrchestrationPhase::RunningAgent, Some(live_pid), worktree);
        let entries = vec![("M1ku".into(), failed), ("M1lj".into(), active)];

        let result = evaluate_existing_minions("owner", "repo", 329, entries, &|_| LockState::Free);

        assert!(
            matches!(result, ExistingMinionCheck::AlreadyRunning),
            "Active non-terminal sibling must still be detected as AlreadyRunning, got: {:?}",
            result
        );
    }

    /// Starting over on an issue that waits for an answer takes it out of
    /// waiting, even if it is also marked in progress.
    #[cfg(unix)]
    #[test]
    fn claiming_waiting_issue_removes_waiting_label() {
        use crate::github::fake_gh::{count, run_in_child};
        let test = "commands::fix::resolve::tests::claiming_waiting_issue_removes_waiting_label";
        let remove_waiting = format!("--remove-label {}", crate::labels::WAITING);
        for (labels, removals) in [
            (r#"{"name":"gru:waiting"}"#, 1),
            (r#"{"name":"gru:waiting"},{"name":"gru:in-progress"}"#, 1),
            // `gh` fails on removing a label the repo doesn't have.
            (r#"{"name":"gru:todo"}"#, 0),
        ] {
            let issue = format!(r#"{{"title":"t","body":"","labels":[{labels}]}}"#);
            let Some(calls) = run_in_child(test, &[("FAKE_ISSUE", &issue)]) else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(claim_issue("github.com", "o", "r", Some(7)));
                return;
            };
            assert_eq!(count(&calls, &remove_waiting), removals, "{calls:?}");
            assert!(
                count(&calls, "--add-label gru:in-progress") >= 1,
                "{calls:?}"
            );
        }
    }
}
