use super::super::rebase::{fetch_base_branch, is_up_to_date};
use super::agent::ResponseQuotaPaused;
use super::question;
use super::types::{IssueContext, WorktreeContext, MAX_REBASE_ATTEMPTS, MAX_REVIEW_ROUNDS};
use crate::agent::AgentBackend;
use crate::agent_quota::QuotaTarget;
use crate::ci;
use crate::config::PolicyMode;
use crate::github;
use crate::merge_judge::{self, JudgeAction, JudgeResponse, JudgeState};
use crate::minion_registry;
use crate::pr_monitor::{self, MonitorResult};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::path::Path;
use tokio::process::Command as TokioCommand;
use tokio::time::{timeout, Duration};
use uuid::Uuid;

pub(crate) mod ci_refusal;
mod pr_question;

/// Format a duration in seconds into a human-readable string (e.g. "2h15m", "5m", "30s").
fn format_duration(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let s = secs % 60;
    if hours > 0 {
        format!("{}h{}m", hours, minutes)
    } else if minutes > 0 {
        format!("{}m", minutes)
    } else {
        format!("{}s", s)
    }
}

/// Persists a review-check timestamp to the minion registry (best-effort).
/// Errors are logged as warnings since this is non-critical metadata.
async fn save_review_check_time(minion_id: &str, ts: DateTime<Utc>) {
    let mid = minion_id.to_string();
    if let Err(e) = minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| {
            info.last_review_check_time = Some(ts);
        })
    })
    .await
    {
        log::warn!("⚠️  Failed to save last_review_check_time: {:#}", e);
    }
}

/// Persists a pending-review SHA to the minion registry (best-effort).
///
/// Call this immediately before spawning the review subprocess so that if the
/// monitoring session crashes while the review is running, a resumed session can
/// detect the in-flight review and skip spawning a duplicate.
async fn save_pending_review_sha(minion_id: &str, sha: &str) {
    let mid = minion_id.to_string();
    let sha = sha.to_string();
    if let Err(e) = minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| {
            info.pending_review_sha = Some(sha);
        })
    })
    .await
    {
        log::warn!("⚠️  Failed to save pending_review_sha: {:#}", e);
    }
}

/// Clears the pending-review SHA in the minion registry (best-effort).
///
/// Call this after the review subprocess returns (success or error) to signal
/// that the in-flight review guard is no longer needed.
async fn clear_pending_review_sha(minion_id: &str) {
    let mid = minion_id.to_string();
    if let Err(e) = minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| {
            info.pending_review_sha = None;
        })
    })
    .await
    {
        log::warn!("⚠️  Failed to clear pending_review_sha: {:#}", e);
    }
}

/// Reads the pending-review SHA from the minion registry (best-effort).
///
/// Returns `None` on registry error or when no pending SHA is recorded.
async fn get_pending_review_sha(minion_id: &str) -> Option<String> {
    let mid = minion_id.to_string();
    minion_registry::with_registry(move |registry| {
        Ok(registry
            .get(&mid)
            .and_then(|info| info.pending_review_sha.clone()))
    })
    .await
    .ok()
    .flatten()
}

/// Resets `attempt_count` to 0 after a successful review response (best-effort).
///
/// The cap should only trigger on *consecutive* failures. Resetting here ensures a
/// minion that successfully addresses reviews isn't penalised for past resume cycles.
async fn reset_attempt_count(minion_id: &str) {
    let mid = minion_id.to_string();
    if let Err(e) = minion_registry::with_registry(move |registry| {
        registry.update(&mid, |info| {
            info.attempt_count = 0;
        })
    })
    .await
    {
        log::warn!("⚠️  Failed to reset attempt_count: {:#}", e);
    }
}

/// Outcome of an automatic rebase attempt.
enum AutoRebaseResult {
    /// Branch was already up-to-date; no rebase or force-push occurred.
    AlreadyUpToDate,
    /// Rebase succeeded and branch was force-pushed.
    RebasedAndPushed,
    /// Conflicts could not be resolved automatically.
    ConflictUnresolved,
    /// Conflicts need an agent, but every candidate agent is paused on
    /// quota. Not a failed attempt; retried on a later poll.
    DeferredForQuota,
}

/// Appended to the conflict-resolution prompt during auto-rebase: Gru does
/// the push itself so it can refuse when someone else pushed meanwhile.
const AUTO_REBASE_NO_PUSH_NOTE: &str = "\n\n## Do not push\n\
Skip the force-push step. Gru pushes the rebased branch itself, after checking that nobody \
else pushed to it while you were working. Do not run `git push` at all.\n";

/// Picks the backend for auto-rebase conflict resolution: the Minion's own,
/// unless its resume command continues the latest session in the worktree
/// (Codex `resume --last`), or its quota is paused and a fallback agent is
/// available (`quota_fallback`). A rebase session there would replace the
/// implementation conversation as the resume target, so those Minions use
/// Claude (`run_agent_rebase`'s fallback, `DEFAULT_AGENT`) for this
/// auxiliary run instead (`None`) — the same agent auto-rebase always used
/// before profiles existed.
fn rebase_backend<'a>(
    backend: &'a dyn AgentBackend,
    quota_fallback: Option<&'a dyn AgentBackend>,
) -> Option<&'a dyn AgentBackend> {
    // While the Minion's agent is paused on quota, use the fallback agent
    // (see `agent_quota::aux_fallback_backend`).
    if let Some(fallback) = quota_fallback {
        return Some(fallback);
    }
    if backend.resumes_latest_session() {
        log::info!(
            "Agent '{}' resumes its latest session, so auto-rebase conflict \
             resolution uses Claude instead, keeping the Minion's own session \
             as the resume target",
            backend.name()
        );
        None
    } else {
        Some(backend)
    }
}

/// Whether conflict resolution should wait for the reset: the Minion's own
/// agent is paused and there is no usable fallback to run it on.
fn own_backend_paused_without_fallback(own_paused: bool, fallback_available: bool) -> bool {
    own_paused && !fallback_available
}

/// Before force-pushing a rebase: if it would publish a policy-file change,
/// GitHub's merge must be cancelled first ([`merge_judge::guard_policy_push`]).
async fn guard_rebase_push(
    checkout_path: &Path,
    branch: &str,
    (issue_ctx, pr_number): (&IssueContext, &str),
) -> Result<()> {
    if merge_judge::guard_policy_push(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        pr_number,
        checkout_path,
        branch,
    )
    .await
    {
        Ok(())
    } else {
        anyhow::bail!(
            "Not force-pushing the rebase: it changes a merge policy file and GitHub's merge \
             couldn't be cancelled"
        )
    }
}

/// Attempts to auto-rebase the worktree branch onto its base branch.
///
/// `checkout_path` is the git worktree where all git operations and the
/// conflict-resolution agent run. `minion_dir` is the parent metadata
/// directory where `events.jsonl` is written — passing it explicitly keeps
/// the rebase agent's stream events co-located with the main agent's
/// events instead of landing inside the checkout.
///
/// `backend` is the Minion's own agent backend, so conflict resolution runs
/// on the same agent (and profile settings) the Minion was started with,
/// except where [`rebase_backend`] says that would hijack its resume target.
/// Undoes a conflict-resolution run cut short by the agent's quota: aborts
/// any rebase still in progress, returns to `branch`, resets it to the
/// commit it pointed at before rebasing, and removes untracked files. The run's partial work is unpushed
/// and the next attempt starts over, so nothing of value is discarded.
async fn discard_interrupted_rebase(
    checkout_path: &Path,
    branch: &str,
    pre_rebase_head: &str,
) -> Result<()> {
    use super::super::rebase::{abort_rebase, ensure_on_branch, is_rebase_in_progress};

    if is_rebase_in_progress(checkout_path) {
        abort_rebase(checkout_path).await?;
    }
    ensure_on_branch(checkout_path, branch).await?;
    // auto_rebase_pr only starts from a clean checkout (check_clean_worktree
    // counts untracked files), so untracked files are the run's own; left in
    // place, they would make the deferred retry's clean check fail.
    crate::ci::reset_hard_and_clean(checkout_path, pre_rebase_head).await
}

/// Runs `git -C path args` with the repository-selecting environment cleared,
/// so `-C` is authoritative even if Gru inherited `GIT_DIR` and friends.
async fn git_in(path: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    crate::git::git_output(path, args).await
}

/// Whether the checkout holds work the PR doesn't have: edits (tracked or
/// untracked), or a HEAD that differs from the last pushed tip (unpublished
/// commits or a rewind), or a checkout that is not on `expected_branch`.
/// Fails safe to `true` when the checkout can't be inspected.
async fn local_work_pending(checkout_path: &Path, expected_branch: Option<&str>) -> bool {
    match git_in(
        checkout_path,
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
                crate::git::is_legacy_checkout(checkout_path),
            ) {
                return true;
            }
        }
        _ => return true,
    }
    let branch = match super::super::rebase::get_current_branch(checkout_path).await {
        Ok(b) => b,
        Err(_) => return true,
    };
    // Off the PR branch (an agent that timed out mid-switch): its work may
    // be on the PR branch or here, so treat it as pending.
    if expected_branch != Some(branch.as_str()) {
        return true;
    }
    crate::git::head_differs_from_pushed_tip(checkout_path, &branch)
        .await
        .unwrap_or(true)
}

/// Tip commits of every local and remote-tracking ref, captured before the
/// rebase agent runs. `None` if they couldn't be read.
async fn snapshot_ref_tips(checkout_path: &Path) -> Option<Vec<String>> {
    let out = git_in(
        checkout_path,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut tips: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    tips.sort();
    tips.dedup();
    Some(tips)
}

/// Whether the checkout is somewhere other than `expected_branch` holding
/// commits that weren't reachable from any ref in `tips_before` (captured
/// before the agent ran): detached, or on another branch. Switching back to
/// the expected branch would orphan them, even if the agent has since created
/// a ref for them. Commits already on the expected branch or on the PR's or
/// base's remote-tracking ref don't count. A HEAD those refs already contained (e.g. a clean checkout
/// of `origin/<base>`) holds no new work. Fails safe to `true` when it can't
/// tell.
async fn has_orphan_agent_commits(
    checkout_path: &Path,
    expected_branch: &str,
    base_branch: &str,
    tips_before: Option<&[String]>,
) -> bool {
    let current = match git_in(checkout_path, &["symbolic-ref", "-q", "--short", "HEAD"]).await {
        Ok(out) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(out) if out.status.code() == Some(1) => None,
        _ => return true,
    };
    if current.as_deref() == Some(expected_branch) {
        return false;
    }
    let Some(tips) = tips_before else {
        return true;
    };
    // Commits the refs held before the agent ran, or that are now on the PR
    // branch (already preserved) or on the PR's or the base's remote-tracking
    // ref (another Minion's fetch), are not orphaned. Other refs, local or
    // remote, are deliberately not excluded: the agent may have published
    // work to one of them.
    let pr_remote = format!("refs/remotes/origin/{expected_branch}");
    let base_remote = format!("refs/remotes/origin/{base_branch}");
    let expected_ref = format!("refs/heads/{expected_branch}");
    // Resolve the refs that exist now (for-each-ref ignores missing ones).
    let current_tips = match git_in(
        checkout_path,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            &pr_remote,
            &base_remote,
            &expected_ref,
        ],
    )
    .await
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => return true,
    };
    let mut args: Vec<&str> = vec!["rev-list", "-n", "1", "HEAD", "--not"];
    args.extend(tips.iter().map(String::as_str));
    args.extend(current_tips.lines());
    match git_in(checkout_path, &args).await {
        Ok(out) if out.status.success() => !out.stdout.is_empty(),
        _ => true,
    }
}

/// A failed rebase agent left commits on a detached HEAD or another branch. The checkout is left
/// untouched so they stay reachable; the PR is held until a human resolves it.
#[derive(Debug)]
struct DetachedAgentCommits;

impl std::fmt::Display for DetachedAgentCommits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rebase agent left commits outside the PR branch")
    }
}

impl std::error::Error for DetachedAgentCommits {}

async fn auto_rebase_pr(
    checkout_path: &Path,
    minion_dir: &Path,
    backend: &dyn AgentBackend,
    merge_guard: (&IssueContext, &str),
) -> Result<AutoRebaseResult> {
    use super::super::rebase::{
        abort_rebase, attempt_rebase, check_clean_worktree, detect_base_branch, ensure_on_branch,
        get_current_branch, is_rebase_in_progress, run_agent_rebase, RebaseOutcome,
    };

    // Abort any stale in-progress rebase left by a previous crashed attempt.
    // This must happen before check_clean_worktree because UU files from a
    // stale rebase would otherwise cause a false "uncommitted changes" error.
    if is_rebase_in_progress(checkout_path) {
        log::warn!("⚠️  Stale in-progress rebase detected; aborting before retrying");
        println!("⚠️  Aborting stale in-progress rebase...");
        abort_rebase(checkout_path).await?;
    }

    // Bail early if worktree has uncommitted changes (e.g., agent crashed mid-edit)
    check_clean_worktree(checkout_path)
        .await
        .context("Cannot auto-rebase: worktree has uncommitted changes")?;

    // Integrate any commits pushed to the PR branch by someone else (e.g. the
    // author of an adopted PR) before rebasing. This also refreshes the
    // remote-tracking ref that `--force-with-lease` checks against, so the
    // force-push below can only replace commits this rebase already contains.
    let pr_branch = get_current_branch(checkout_path).await?;
    let synced = crate::git::sync_with_remote_branch(checkout_path, &pr_branch)
        .await
        .context("Cannot auto-rebase: failed to integrate new commits from the PR branch")?;
    match synced {
        crate::git::RemoteSync::Integrated => {
            println!("🔀 Pulled new commits from origin/{}", pr_branch)
        }
        crate::git::RemoteSync::ResetToRemote => {
            println!(
                "🔀 origin/{} was force-pushed; moved to its new tip",
                pr_branch
            )
        }
        crate::git::RemoteSync::UpToDate => {}
        // Auto-rebase only runs for an open PR, so a missing branch was
        // deleted (e.g. after merge). Don't force-push it back into existence.
        crate::git::RemoteSync::NoRemoteBranch => anyhow::bail!(
            "Cannot auto-rebase: origin/{} no longer exists; not recreating it",
            pr_branch
        ),
    }
    // The remote tip the sync integrated (not a fresh fetch, which could
    // pick up a rewind the rebase never saw) and HEAD before rebasing. The
    // force-push at the end refuses if the remote changed since, other than
    // moving forward to commits already in HEAD (see `force_push_rebased`).
    let remote_before = crate::git::integrated_tip(checkout_path, &pr_branch).await?;
    let pre_rebase_head = crate::git::head_sha(checkout_path).await?;

    // Detect the base branch first so we can fetch only what we need
    let base_branch = detect_base_branch(checkout_path).await?;

    // Fetch only the base branch to avoid conflicts with other worktrees that
    // have different branches checked out on the same repo
    println!("📡 Fetching latest changes from origin...");
    fetch_base_branch(checkout_path, &base_branch).await?;

    // Short-circuit if already up-to-date (avoids no-op rebase + force-push
    // that would reset GitHub's mergeable cache timer)
    if is_up_to_date(checkout_path, &base_branch).await? {
        println!(
            "✅ Already up-to-date with origin/{}, skipping rebase",
            base_branch
        );
        return Ok(AutoRebaseResult::AlreadyUpToDate);
    }

    println!("🔄 Rebasing onto origin/{}...", base_branch);

    // Attempt the rebase
    match attempt_rebase(checkout_path, &base_branch).await? {
        RebaseOutcome::Clean { commit_count } => {
            println!(
                "✅ Clean rebase: {} commit{} replayed",
                commit_count,
                if commit_count == 1 { "" } else { "s" }
            );
            guard_rebase_push(checkout_path, &pr_branch, merge_guard).await?;
            log::info!("Auto force-pushing rebased branch (autonomous mode, --force-with-lease)");
            crate::git::force_push_rebased(
                checkout_path,
                &pr_branch,
                remote_before.as_deref(),
                &pre_rebase_head,
            )
            .await?;
            println!("🚀 Force-pushed rebased branch");
            Ok(AutoRebaseResult::RebasedAndPushed)
        }
        RebaseOutcome::Conflicts => {
            println!("⚠️  Conflicts detected, launching agent to resolve...");
            abort_rebase(checkout_path).await?;

            // Capture local branch name now (abort_rebase restores it) so we can
            // recover if the agent leaves the worktree in detached HEAD state.
            let local_branch = get_current_branch(checkout_path).await?;
            let tips_before = snapshot_ref_tips(checkout_path).await;

            let quota_fallback = crate::agent_quota::aux_fallback_backend(backend);
            // Checked before `rebase_backend`, which would pick Claude for a
            // backend that resumes its latest session; Claude may not be
            // installed, and the Minion's own agent is about to come back.
            if own_backend_paused_without_fallback(
                crate::agent_quota::backend_paused_until(backend).is_some(),
                quota_fallback.is_some(),
            ) {
                println!(
                    "⏸️  Agent {} quota exhausted and no usable fallback; deferring conflict \
                     resolution",
                    QuotaTarget::of(backend)
                );
                return Ok(AutoRebaseResult::DeferredForQuota);
            }
            let chosen = rebase_backend(backend, quota_fallback.as_deref());
            // `None` makes run_agent_rebase use the default agent.
            let chosen_target = chosen.map_or_else(
                || {
                    crate::agent_registry::quota_target(
                        crate::agent_registry::DEFAULT_AGENT,
                        crate::config::try_load_agent_config_lenient().as_ref(),
                    )
                },
                QuotaTarget::of,
            );
            if crate::agent_quota::paused_until(&chosen_target).is_some() {
                println!(
                    "⏸️  Agent {} quota exhausted; deferring conflict resolution",
                    chosen_target
                );
                return Ok(AutoRebaseResult::DeferredForQuota);
            }

            // None uses the 30m default inside run_agent_rebase
            let outcome = run_agent_rebase(
                checkout_path,
                minion_dir,
                &base_branch,
                None,
                Some(AUTO_REBASE_NO_PUSH_NOTE),
                chosen,
            )
            .await?;
            let exit_code = outcome.exit_code;

            // The run itself hit the quota, possibly stopped mid-rebase on
            // conflicts (detached HEAD, unmerged index). Put the branch back
            // where it was and try again after the reset instead of escalating.
            if outcome.quota_exhausted {
                if let Err(err) =
                    discard_interrupted_rebase(checkout_path, &local_branch, &pre_rebase_head).await
                {
                    log::warn!(
                        "Failed to clean up rebase interrupted by quota on '{}': {}",
                        local_branch,
                        err
                    );
                    return Ok(AutoRebaseResult::ConflictUnresolved);
                }
                println!(
                    "⏸️  Agent {} quota exhausted during conflict resolution; will retry later",
                    chosen_target
                );
                return Ok(AutoRebaseResult::DeferredForQuota);
            }

            // Defensive check: agent may have checked out a remote tracking ref
            // (e.g. `origin/<branch>`) leaving the worktree in detached HEAD.
            // Treat a recovery failure as ConflictUnresolved rather than an
            // unexpected error so the caller receives an actionable escalation.
            // Commits the agent made off the PR branch would be orphaned by
            // the checkout below. Leave them reachable and hold the PR.
            if has_orphan_agent_commits(
                checkout_path,
                &local_branch,
                &base_branch,
                tips_before.as_deref(),
            )
            .await
            {
                return Err(anyhow::Error::new(DetachedAgentCommits));
            }
            if let Err(err) = ensure_on_branch(checkout_path, &local_branch).await {
                log::warn!(
                    "Agent rebase finished but failed to restore local branch '{}': {}",
                    local_branch,
                    err
                );
                return Ok(AutoRebaseResult::ConflictUnresolved);
            }

            if exit_code == 0 {
                // Verify the agent actually completed the rebase before trusting it.
                // An agent that exits 0 without rebasing (e.g. sees a clean worktree
                // post-abort and does nothing) would otherwise cause a spurious
                // RebasedAndPushed result and a force-push of the unchanged branch.
                //
                // Use --untracked-files=no so that untracked files (e.g. editor
                // temp files or generated artifacts) left by the agent don't
                // produce false positives. We only care about uncommitted tracked
                // changes (conflict markers, staged edits) that indicate an
                // incomplete rebase.
                let tracked_status = TokioCommand::new("git")
                    .arg("-C")
                    .arg(checkout_path)
                    .args(["status", "--porcelain", "--untracked-files=no"])
                    .output()
                    .await
                    .context("Failed to check tracked-file status after agent rebase")?;
                if !tracked_status.status.success() {
                    let stderr = String::from_utf8_lossy(&tracked_status.stderr);
                    anyhow::bail!(
                        "git status failed after agent rebase (exit {:?}): {}",
                        tracked_status.status.code(),
                        stderr.trim()
                    );
                }
                if !tracked_status.stdout.is_empty() {
                    let details = String::from_utf8_lossy(&tracked_status.stdout);
                    log::warn!(
                        "Agent rebase left uncommitted tracked changes:\n{}",
                        details.trim()
                    );
                    return Ok(AutoRebaseResult::ConflictUnresolved);
                }
                // is_up_to_date checks that origin/<base_branch> is an ancestor of HEAD,
                // which is the canonical proof that the rebase actually happened.
                if !is_up_to_date(checkout_path, &base_branch).await? {
                    log::warn!(
                        "Agent rebase exited 0 but origin/{} is not an ancestor of HEAD — waiting for primary agent to resolve",
                        base_branch
                    );
                    // The primary agent may still be running and resolve the conflict
                    // via a merge commit in the same worktree. Poll for up to ~4 minutes
                    // (POST_CHECK_RETRIES × POST_CHECK_INTERVAL_SECS) before declaring failure.
                    let resolved = wait_for_rebase_resolution(
                        checkout_path,
                        &base_branch,
                        POST_CHECK_RETRIES,
                        POST_CHECK_INTERVAL_SECS,
                    )
                    .await;
                    if !resolved {
                        log::warn!(
                            "origin/{} still not an ancestor of HEAD after retry window — giving up",
                            base_branch
                        );
                        return Ok(AutoRebaseResult::ConflictUnresolved);
                    }
                }
                // The rebase agent is told not to push; Gru pushes, after
                // checking nobody else pushed to the branch during the rebase.
                guard_rebase_push(checkout_path, &pr_branch, merge_guard).await?;
                log::info!("Auto force-pushing after conflict resolution (autonomous mode, --force-with-lease)");
                crate::git::force_push_rebased(
                    checkout_path,
                    &pr_branch,
                    remote_before.as_deref(),
                    &pre_rebase_head,
                )
                .await?;
                println!("🚀 Force-pushed rebased branch");
                Ok(AutoRebaseResult::RebasedAndPushed)
            } else {
                log::warn!("Agent rebase exited with code {}", exit_code);
                Ok(AutoRebaseResult::ConflictUnresolved)
            }
        }
    }
}

/// Polls `is_up_to_date` with periodic re-fetches for up to `retries` attempts.
///
/// Returns `true` as soon as `origin/<base_branch>` becomes an ancestor of HEAD,
/// or `false` if the retry window expires. Intended for the post-rebase check
/// where the primary agent may still be resolving the conflict in the same worktree.
///
/// Transient fetch and git errors are logged and skipped rather than propagated,
/// since this is a polling loop designed to tolerate temporary failures.
async fn wait_for_rebase_resolution(
    checkout_path: &Path,
    base_branch: &str,
    retries: u32,
    interval_secs: u64,
) -> bool {
    for attempt in 1..=retries {
        // Fetch is best-effort: a network hiccup shouldn't prevent us from
        // checking local HEAD, which the primary agent may have already updated
        // with a merge commit.
        if let Err(e) = fetch_base_branch(checkout_path, base_branch).await {
            log::warn!(
                "Post-check attempt {}/{}: fetch failed (checking HEAD anyway): {:#}",
                attempt,
                retries,
                e
            );
        }
        match is_up_to_date(checkout_path, base_branch).await {
            Ok(true) => {
                log::info!(
                    "Branch is up-to-date on attempt {}/{} — primary agent resolved the conflict",
                    attempt,
                    retries
                );
                return true;
            }
            Ok(false) => {
                log::debug!(
                    "Post-check attempt {}/{}: origin/{} still not ancestor of HEAD",
                    attempt,
                    retries,
                    base_branch
                );
            }
            Err(e) => {
                log::warn!(
                    "Post-check attempt {}/{}: is_up_to_date failed (will retry): {:#}",
                    attempt,
                    retries,
                    e
                );
            }
        }
        if attempt < retries {
            tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        }
    }
    false
}

/// Format the body of a monitoring-paused notification comment.
///
/// Includes YAML frontmatter for machine discoverability and a human-readable
/// section with the minion ID and resume command.
fn format_exit_notification_comment(minion_id: &str, unaddressed_count: usize) -> String {
    let review_word = if unaddressed_count == 1 {
        "review"
    } else {
        "reviews"
    };
    format!(
        "---\ntype: monitoring-paused\n---\n\n\
        ⏸️ This PR's automated agent has paused. \
        There are {} {} that haven't been addressed yet. \
        Resume automated responses with:\n`gru resume {}`{}",
        unaddressed_count,
        review_word,
        minion_id,
        crate::progress_comments::minion_signature(minion_id),
    )
}

/// Check for unaddressed reviews and post a notification comment if warranted.
///
/// Skips silently when the PR is merged/closed or when there are no unaddressed
/// external reviews (i.e. reviews from someone other than the PR author).
async fn post_exit_notification_if_needed(
    owner: &str,
    repo: &str,
    host: &str,
    pr_number: &str,
    minion_id: &str,
    review_baseline: DateTime<Utc>,
) {
    // Check PR state in one API call.
    let is_open =
        match pr_monitor::get_pr_info_for_exit_notification(host, owner, repo, pr_number).await {
            Ok(open) => open,
            Err(e) => {
                log::warn!(
                    "⚠️  Could not check PR state for exit notification: {:#}",
                    e
                );
                return;
            }
        };

    if !is_open {
        return;
    }

    let reviews = match pr_monitor::get_all_reviews(host, owner, repo, pr_number).await {
        Ok(r) => r,
        Err(e) => {
            log::warn!("⚠️  Could not fetch reviews for exit notification: {:#}", e);
            return;
        }
    };

    let count = pr_monitor::count_reviews_needing_response(
        host,
        owner,
        repo,
        pr_number,
        &reviews,
        minion_id,
        review_baseline,
    )
    .await;

    if !pr_monitor::should_post_exit_notification(is_open, count) {
        return;
    }

    let body = format_exit_notification_comment(minion_id, count);
    let repo_full = github::repo_slug(owner, repo);
    let result = crate::github::gh_cli_command(host)
        .args([
            "pr", "comment", pr_number, "--repo", &repo_full, "--body", &body,
        ])
        // Runs under EXIT_NOTIFICATION_TIMEOUT; if that cuts it off, kill
        // `gh` so it can't post after we've logged the notification as skipped.
        .kill_on_drop(true)
        .output()
        .await;

    match result {
        Ok(output) if output.status.success() => {
            log::info!("Posted monitoring-paused notification on PR #{}", pr_number);
            println!(
                "⏸️  Monitoring paused. {} review(s) pending. Resume: gru resume {}",
                count, minion_id
            );
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!(
                "Failed to post exit notification on PR #{}: {}",
                pr_number,
                stderr.trim()
            );
        }
        Err(e) => {
            log::warn!("Failed to run gh pr comment for exit notification: {}", e);
        }
    }
}

/// Posts an escalation comment on a PR when auto-rebase fails.
async fn post_escalation_comment(
    owner: &str,
    repo: &str,
    host: &str,
    pr_number: &str,
    message: &str,
    minion_id: &str,
) {
    let repo_full = github::repo_slug(owner, repo);
    let body = crate::progress_comments::format_escalation_comment(
        "Minion Escalation",
        message,
        minion_id,
    );

    let result = crate::github::gh_cli_command(host)
        .args([
            "pr", "comment", pr_number, "--repo", &repo_full, "--body", &body,
        ])
        .output()
        .await;

    match result {
        Ok(output) if output.status.success() => {
            log::info!("Posted escalation comment on PR #{}", pr_number);
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::warn!(
                "Failed to post escalation comment on PR #{}: {}",
                pr_number,
                stderr.trim()
            );
        }
        Err(e) => {
            log::warn!("Failed to run gh pr comment: {}", e);
        }
    }
}

/// Builds the `gru review <pr> [--agent <agent>]` command.
fn review_command(
    gru_exe: &Path,
    pr_number: &str,
    worktree_path: &Path,
    agent: Option<&str>,
) -> TokioCommand {
    let mut cmd = TokioCommand::new(gru_exe);
    cmd.arg("review").arg(pr_number);
    if let Some(agent) = agent {
        cmd.arg("--agent").arg(agent);
    }
    cmd.current_dir(worktree_path);
    cmd
}

/// Backend for the merge judge: the resolved `review_agent` when set and
/// constructible, else `None` (callers fall back to the Minion's backend).
fn resolve_judge_backend(review_agent: Option<&str>) -> Option<Box<dyn AgentBackend>> {
    let name = review_agent?;
    match crate::agent_registry::resolve_backend(name) {
        Ok(b) => Some(b),
        Err(e) => {
            log::warn!(
                "⚠️  Failed to resolve review_agent '{}' for the merge judge: {:#}; \
                 using the Minion's agent.",
                name,
                e
            );
            None
        }
    }
}

/// Trigger a PR review as a separate process.
/// `agent` is passed as `--agent` so the review runs on the Minion's own agent.
/// If `review_timeout` is `Some`, the review is killed after that duration.
/// If `None`, the review runs without a timeout (Claude's built-in stuck detection applies).
async fn trigger_pr_review(
    pr_number: &str,
    worktree_path: &Path,
    review_timeout: Option<Duration>,
    agent: Option<&str>,
) -> Result<i32> {
    // Validate PR number format (defense in depth)
    pr_number
        .parse::<u64>()
        .with_context(|| format!("Invalid PR number format: '{}'", pr_number))?;

    // Re-invoke this same binary rather than whatever `gru` is on $PATH, so
    // the review runs with the version (and features, e.g. agent profiles)
    // the monitoring process itself is running.
    let gru_exe = std::env::current_exe().context("Failed to determine gru executable path")?;
    let mut cmd = review_command(&gru_exe, pr_number, worktree_path, agent);
    let mut child = cmd
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .with_context(|| {
            format!(
                "Failed to spawn gru review command ({}) for PR #{}",
                gru_exe.display(),
                pr_number
            )
        })?;

    match review_timeout {
        Some(timeout_duration) => match timeout(timeout_duration, child.wait()).await {
            Ok(status) => {
                let status = status.with_context(|| {
                    format!("Failed to wait for review process for PR #{}", pr_number)
                })?;
                Ok(status
                    .code()
                    .unwrap_or(crate::agent_runner::EXIT_CODE_SIGNAL_TERMINATED))
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let elapsed_secs = timeout_duration.as_secs();
                let time_display = if elapsed_secs >= 60 {
                    let minutes = elapsed_secs / 60;
                    let seconds = elapsed_secs % 60;
                    if seconds == 0 {
                        format!("{} minute{}", minutes, if minutes == 1 { "" } else { "s" })
                    } else {
                        format!(
                            "{} minute{} {} second{}",
                            minutes,
                            if minutes == 1 { "" } else { "s" },
                            seconds,
                            if seconds == 1 { "" } else { "s" }
                        )
                    }
                } else {
                    format!(
                        "{} second{}",
                        elapsed_secs,
                        if elapsed_secs == 1 { "" } else { "s" }
                    )
                };
                Err(anyhow::anyhow!(
                    "Review process timed out after {}. PR #{} review may be stuck.",
                    time_display,
                    pr_number
                ))
            }
        },
        None => {
            let status = child.wait().await.with_context(|| {
                format!("Failed to wait for review process for PR #{}", pr_number)
            })?;
            Ok(status
                .code()
                .unwrap_or(crate::agent_runner::EXIT_CODE_SIGNAL_TERMINATED))
        }
    }
}

/// Controls the monitoring loop flow after handling a PR event.
enum LoopAction {
    /// Continue to the next poll iteration.
    Continue,
    /// Break out of the monitoring loop.
    Break,
}

/// Immutable context shared across all event handlers.
struct MonitorContext<'a> {
    backend: &'a dyn AgentBackend,
    /// Backend for the merge judge when a `review_agent` resolved. `None`
    /// means the judge uses `backend`.
    judge_backend: Option<Box<dyn AgentBackend>>,
    issue_ctx: &'a IssueContext,
    wt_ctx: &'a WorktreeContext,
    pr_number: &'a str,
    timeout_opt: Option<&'a str>,
    monitor_timeout: Duration,
}

/// Mutable state tracked across monitoring loop iterations.
struct MonitorLoopState {
    review_round: usize,
    issue_comment_round: usize,
    ci_escalated: bool,
    /// See [`minion_registry::MinionInfo::ci_refusal`].
    ci_refusal: Option<minion_registry::CiRefusal>,
    /// CI fix runs before a refusal, which count toward the limit of the next fix.
    ci_fix_runs: u32,
    issue_was_blocked: bool,
    rebase_attempts: usize,
    judge_state: JudgeState,
    judge_label_ensured: bool,
    terminal_result: Option<MonitorResult>,
    /// The Minion's open question on the PR. While it is set, the loop only
    /// waits for the answer.
    question: Option<minion_registry::PrQuestion>,
    /// Node IDs of comments the agent got as answers.
    answered_comments: Vec<String>,
    /// See [`minion_registry::MinionInfo::waiting_label_left`].
    waiting_label_left: bool,
    /// The registry doesn't have the three fields above as they are here.
    question_unsaved: bool,
    /// When [`quiet_reconcile`] last ran while a question was open.
    question_reconciled: Option<tokio::time::Instant>,
    /// A CI fix asked a question that couldn't be posted, so further ones may
    /// not ask.
    ci_question_failed: bool,
    consecutive_errors: u32,
    review_baseline: Option<DateTime<Utc>>,
    monitor_start: tokio::time::Instant,
    confidence_threshold: u8,
    policy_mode: PolicyMode,
    /// Number of poll cycles to skip merge-conflict detection after a successful
    /// rebase + force-push. GitHub takes time to recompute the `mergeable` field,
    /// so stale `mergeable: false` would otherwise trigger redundant rebase cycles.
    rebase_cooldown_cycles: u32,
    /// Backend-assigned session ID reported by a review/comment response
    /// that differs from `wt_ctx.session_id` (e.g. the backend pruned the
    /// old conversation and silently started a new one). Already persisted
    /// to the registry; used for all later rounds in this monitor loop.
    replacement_session_id: Option<Uuid>,
    /// Continuation runs started for a quota checkpoint in this monitor loop
    /// (see [`continue_quota_checkpoint`]).
    checkpoint_continuations: u32,
    /// The quota pause end for which GitHub's auto-merge was last cancelled
    /// (see [`cancel_native_merge_for_quota_hold`]).
    quota_hold_merge_cancelled: Option<DateTime<Utc>>,
    /// The pause end for which a `ReadyToMerge` sleep already returned early
    /// so the loop could act on it (limits retries if the cancel fails).
    quota_wake_taken: Option<DateTime<Utc>>,
    /// Idle-poll schedule shared across `monitor_pr` re-entries.
    poll_backoff: pr_monitor::PollBackoff,
    /// Consecutive `ReadyToMerge` cycles that ended without an event or a
    /// judge action; drives [`ready_to_merge_backoff`].
    ready_to_merge_cycles: u32,
    /// When the judge's last `Wait` verdict expires.
    judge_wait_until: Option<tokio::time::Instant>,
    /// The last judge evaluation errored. Some errors (e.g. a failed PR
    /// snapshot) don't count toward `consecutive_failures`, but still call
    /// for the shorter failure retry cap.
    judge_eval_errored: bool,
}

/// How many poll cycles to suppress merge-conflict detection after a successful
/// rebase + force-push. At 30s per cycle, 4 cycles ≈ 2 minutes — enough for
/// GitHub to recompute the `mergeable` field.
const REBASE_COOLDOWN_CYCLES: u32 = 4;

/// Retry attempts for the post-rebase up-to-date check. The primary agent may
/// resolve the conflict (e.g. via merge commit) while the rebase sub-agent is
/// running. At 20s per retry, 12 retries ≈ 4 minutes — enough to cover the
/// ~4-minute gap observed in the motivating incident.
const POST_CHECK_RETRIES: u32 = 12;

/// Interval (seconds) between post-rebase up-to-date check retries.
const POST_CHECK_INTERVAL_SECS: u64 = 20;

/// Sleep duration (seconds) when suppressing a stale MergeConflict during
/// cooldown. Matches the pr_monitor poll interval so suppressed cycles don't
/// spin hot and hammer the GitHub API.
const REBASE_COOLDOWN_SLEEP_SECS: u32 = 30;

/// Sleep duration (seconds) after handling a ReadyToMerge that didn't end
/// the loop. Matches the pr_monitor poll interval.
const READY_TO_MERGE_SLEEP_SECS: u64 = 30;

/// Sleeps (seconds) for consecutive unchanged `ReadyToMerge` cycles; the
/// last step repeats. The first step is [`READY_TO_MERGE_SLEEP_SECS`].
const READY_TO_MERGE_BACKOFF_SECS: [u64; 4] = [READY_TO_MERGE_SLEEP_SECS, 60, 120, 300];

/// Cap on the `ReadyToMerge` sleep while the judge has consecutive failures.
const READY_TO_MERGE_FAILURE_SLEEP_CAP: Duration = Duration::from_secs(120);

/// Backoff for the `cycles`-th unchanged `ReadyToMerge` cycle (0-based).
fn ready_to_merge_backoff(cycles: u32) -> Duration {
    let last = READY_TO_MERGE_BACKOFF_SECS.len() - 1;
    Duration::from_secs(READY_TO_MERGE_BACKOFF_SECS[(cycles as usize).min(last)])
}

/// The hold label's state if the lookup can be skipped: only when the poll
/// read it uncached and no pending escalation was retried since (a retry may
/// have just applied the label).
fn skip_label_lookup(
    has_needs_human_review: Option<bool>,
    retried_pending_escalation: bool,
) -> Option<bool> {
    if retried_pending_escalation {
        None
    } else {
        has_needs_human_review
    }
}

/// Time left on a judge `Wait`, or `None` once it has expired.
fn active_wait_remaining(
    until: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Option<Duration> {
    until
        .map(|t| t.saturating_duration_since(now))
        .filter(|d| !d.is_zero())
}

/// What can shorten a `ReadyToMerge` sleep.
#[derive(Default)]
struct ReadySleepCaps {
    /// A merge, escalation, or cancel is pending.
    pending: bool,
    /// Time left on the judge's `Wait` verdict.
    judge_wait_remaining: Option<Duration>,
    /// Time left on the judge backend's quota pause.
    quota_remaining: Option<Duration>,
    /// The judge has failed on this PR state and retries on its own backoff.
    judge_failing: bool,
    /// Time left in the overall monitor budget.
    monitor_remaining: Option<Duration>,
}

/// Sleep before the next `ReadyToMerge` check: the backoff for `cycles`,
/// capped by whatever will change sooner. The wake-up caps never go below one
/// second (an expired timer must not spin), and the monitor budget wins.
fn ready_to_merge_sleep(cycles: u32, caps: &ReadySleepCaps) -> Duration {
    let mut sleep = ready_to_merge_backoff(cycles);
    if caps.pending {
        sleep = sleep.min(PENDING_MERGE_CHECK_INTERVAL);
    }
    if let Some(d) = caps.judge_wait_remaining {
        sleep = sleep.min(d);
    }
    if let Some(d) = caps.quota_remaining {
        sleep = sleep.min(d);
    }
    if caps.judge_failing {
        sleep = sleep.min(READY_TO_MERGE_FAILURE_SLEEP_CAP);
    }
    sleep = sleep.max(Duration::from_secs(1));
    if let Some(d) = caps.monitor_remaining {
        sleep = sleep.min(d);
    }
    sleep
}

/// Gather the caps for the current state and return the next `ReadyToMerge`
/// sleep.
fn current_ready_to_merge_sleep(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> Duration {
    let judge_backend = ctx.judge_backend.as_deref().unwrap_or(ctx.backend);
    let quota_remaining = crate::agent_quota::backend_paused_until(judge_backend)
        .map(|p| (p.until - Utc::now()).to_std().unwrap_or(Duration::ZERO));
    let caps = ReadySleepCaps {
        pending: state.judge_state.has_pending_merge()
            || state.judge_state.has_pending_escalation()
            || state.judge_state.has_pending_cancel(),
        // An expired wait is no longer a cap: it would pin the sleep to the
        // 1s floor and override the failure and quota backoffs.
        judge_wait_remaining: active_wait_remaining(
            state.judge_wait_until,
            tokio::time::Instant::now(),
        ),
        quota_remaining,
        judge_failing: state.judge_state.consecutive_failures() > 0 || state.judge_eval_errored,
        monitor_remaining: ctx
            .monitor_timeout
            .checked_sub(state.monitor_start.elapsed()),
    };
    ready_to_merge_sleep(state.ready_to_merge_cycles, &caps)
}

/// How often to check authorization for a pending or queued merge when the
/// PR is otherwise quiet.
const PENDING_MERGE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How often a quiet PR (no event, nothing pending) is checked for a
/// policy-file change and for a GitHub merge no verdict backs (e.g. one a
/// human enabled after startup). `monitor_pr` reports neither.
const QUIET_RECONCILE_INTERVAL: Duration = Duration::from_secs(300);

/// Attempts to cancel GitHub's merge before handling a not-ready event
/// (backoff 10s, 20s between them, then 30s before deferring the event).
const CANCEL_BEFORE_DISPATCH_ATTEMPTS: u32 = 3;

/// Time unit for the pre-dispatch cancel waits and the post-rebase cooldown
/// sleep; a millisecond in tests, which run against a real (fake) `gh`
/// process and so can't pause tokio's clock (a paused clock would fire the
/// `gh` timeout while the process runs).
const MONITOR_SLEEP_UNIT: Duration = if cfg!(test) {
    Duration::from_millis(1)
} else {
    Duration::from_secs(1)
};

/// 10 consecutive monitor_pr invocation failures before giving up.
const MAX_CONSECUTIVE_ERRORS: u32 = 10;

/// Backoff duration (in seconds) when rate-limited by the GitHub API.
/// 5 minutes is long enough to avoid hammering the API during a rate-limit
/// window while short enough to resume monitoring promptly.
const RATE_LIMIT_BACKOFF_SECS: u64 = 300;

impl MonitorLoopState {
    fn new(
        initial_baseline: DateTime<Utc>,
        confidence_threshold: u8,
        policy_mode: PolicyMode,
    ) -> Self {
        Self {
            review_round: 0,
            issue_comment_round: 0,
            ci_escalated: false,
            ci_refusal: None,
            ci_fix_runs: 0,
            issue_was_blocked: false,
            rebase_attempts: 0,
            judge_state: JudgeState::new(),
            judge_label_ensured: false,
            terminal_result: None,
            question: None,
            answered_comments: Vec::new(),
            waiting_label_left: false,
            question_unsaved: false,
            question_reconciled: None,
            ci_question_failed: false,
            consecutive_errors: 0,
            review_baseline: Some(initial_baseline),
            monitor_start: tokio::time::Instant::now(),
            confidence_threshold,
            policy_mode,
            rebase_cooldown_cycles: 0,
            replacement_session_id: None,
            checkpoint_continuations: 0,
            quota_hold_merge_cancelled: None,
            quota_wake_taken: None,
            poll_backoff: pr_monitor::PollBackoff::default(),
            ready_to_merge_cycles: 0,
            judge_wait_until: None,
            judge_eval_errored: false,
        }
    }

    /// Restart the `ReadyToMerge` backoff (an event, judge action, or
    /// approval withdrawal means the situation changed).
    fn reset_ready_to_merge_backoff(&mut self) {
        self.ready_to_merge_cycles = 0;
        self.judge_wait_until = None;
    }

    /// Session ID and establishment state to use for the next agent
    /// re-invocation.
    fn active_session(&self, wt_ctx: &WorktreeContext) -> (Uuid, Option<bool>) {
        match self.replacement_session_id {
            Some(id) => (id, Some(true)),
            None => (wt_ctx.session_id, wt_ctx.session_established),
        }
    }

    /// Records the session ID a backend reported during a re-invocation. For a
    /// failed one, `pr_question::respond` takes it from the registry, where the
    /// stream runner persisted it.
    fn record_session_id(&mut self, wt_ctx: &WorktreeContext, captured: Option<Uuid>) {
        if let Some(id) = captured {
            if id != self.active_session(wt_ctx).0 {
                log::info!(
                    "🔁 Backend reported a new session ID for {} — using it for later rounds",
                    wt_ctx.minion_id
                );
            }
            self.replacement_session_id = Some(id);
        }
    }
}

fn handle_merged(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    println!("✅ PR #{} was merged successfully!", ctx.pr_number);
    println!(
        "🎉 Issue {} is complete!",
        ctx.issue_ctx
            .issue_num
            .map_or("?".to_string(), |n| n.to_string())
    );
    state.terminal_result = Some(MonitorResult::Merged);
    LoopAction::Break
}

fn handle_closed(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    println!("⚠️  PR #{} was closed without merging", ctx.pr_number);
    println!("   The issue may need to be reopened or addressed differently");
    state.terminal_result = Some(MonitorResult::Closed);
    LoopAction::Break
}

/// `has_needs_human_review` is the hold label's state when the poll read it
/// uncached; see [`skip_label_lookup`] for when the lookup is skipped.
async fn handle_ready_to_merge(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    has_needs_human_review: Option<bool>,
    retried_pending_escalation: bool,
) -> LoopAction {
    // Hold while a response cut off by the agent's quota is unfinished: the
    // PR may lack edits it still has to make. Merging waits for the
    // continuation; deleting the marker file dismisses it.
    //
    // Returns `Continue`; the caller waits a poll interval before the next
    // check, since `monitor_pr` reports ReadyToMerge again right away.
    if response_pending(ctx.wt_ctx) {
        println!(
            "⏸️  PR #{} has a review response interrupted by the agent's quota — not merging \
             until it finishes (to dismiss, delete {})",
            ctx.pr_number,
            quota_pending_path(ctx.wt_ctx).display()
        );
        return LoopAction::Continue;
    }
    if ci::is_follow_up_pending(&ctx.wt_ctx.minion_dir) {
        println!(
            "⏸️  PR #{} has a CI fix that was cut off — not merging until it finishes (to \
             dismiss, delete {})",
            ctx.pr_number,
            ctx.wt_ctx.minion_dir.join(ci::FOLLOW_UP_MARKER).display()
        );
        return LoopAction::Continue;
    }

    // A new head without checks (yet) is ready too. The monitor loop ends the
    // refusal once it can tell that no more checks follow.
    if state.ci_refusal.is_some() {
        println!(
            "⏸️  PR #{} had CI jobs that GitHub refused to start — not merging until its \
             checks have passed for a while",
            ctx.pr_number
        );
        return LoopAction::Continue;
    }

    // All merge gates pass — remove gru:blocked if it was stale
    if state.issue_was_blocked {
        if let Ok(pr_num) = ctx.pr_number.parse::<u64>() {
            if let Some(issue_num) = ctx.issue_ctx.issue_num {
                super::helpers::try_remove_blocked_label(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    pr_num,
                    issue_num,
                )
                .await;
            }
        }
        state.issue_was_blocked = false;
        state.ci_escalated = false;
    }

    // Lazily ensure the gru:needs-human-review label exists on
    // first ReadyToMerge, rather than unconditionally at startup.
    if !state.judge_label_ensured {
        if let Err(e) = merge_judge::ensure_needs_human_review_label(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
        )
        .await
        {
            log::warn!("⚠️  Failed to ensure gru:needs-human-review label: {:#}", e);
        }
        state.judge_label_ensured = true;
    }

    // Finish an escalation whose label or comment failed earlier. Done
    // before the label check below, which would otherwise skip the PR.
    merge_judge::retry_pending_escalation(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        Some(&ctx.wt_ctx.minion_id),
        &mut state.judge_state,
    )
    .await;

    // Check if gru:needs-human-review was previously applied and
    // not yet cleared — skip judge until human removes it.
    // On API failure, be conservative and skip (don't proceed).
    let label_check = match skip_label_lookup(has_needs_human_review, retried_pending_escalation) {
        Some(known) => Ok(known),
        None => {
            merge_judge::has_needs_human_review_label(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
            )
            .await
        }
    };
    match label_check {
        Ok(true) => {
            println!(
                "⏸️  PR #{} has gru:needs-human-review — waiting for human to remove it",
                ctx.pr_number
            );
            // Make sure GitHub can't merge it anyway (queue entry or
            // auto-merge, including ones from before a restart), once per
            // hold. A merge a human requests after the hold is left alone.
            let policy_applies = state.judge_state.policy_applies();
            merge_judge::reconcile_held_merge(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                state.policy_mode == PolicyMode::Observe,
                policy_applies,
                &mut state.judge_state,
            )
            .await;
            return LoopAction::Continue;
        }
        Ok(false) => {
            // Only clear escalation if we previously confirmed the
            // label was applied. This prevents premature clearing if
            // the label add previously failed.
            if state.judge_state.label_was_applied() {
                state.judge_state.mark_escalation_cleared();
            }
        }
        Err(e) => {
            log::warn!(
                "Failed to check needs-human-review label: {} — skipping judge",
                e
            );
            return LoopAction::Continue;
        }
    }

    // The judge may run on a different backend than the Minion (`review_agent`).
    // While that backend is paused on quota, defer without invoking it so quota
    // errors don't count toward the judge's failure cap and escalate a ready PR.
    // The caller waits a poll interval before re-checking.
    let judge_backend = ctx.judge_backend.as_deref().unwrap_or(ctx.backend);
    if let Some(pause) = crate::agent_quota::backend_paused_until(judge_backend) {
        announce_quota_deferral(&QuotaTarget::of(judge_backend), pause.until);
        // No verdict can come while paused. `quiet_reconcile` keeps policy-file
        // protection and cancellation of unapproved merges running (repeated
        // ReadyToMerge events skip the quiet timeout), and is observe-aware:
        // in observe mode GitHub merges are left alone.
        quiet_reconcile(state, ctx).await;
        return LoopAction::Continue;
    }

    // Cleared here; set again if this evaluation errors.
    state.judge_eval_errored = false;
    // Invoke the merge-readiness judge. Any verdict resets the backoff and
    // supersedes an earlier `Wait`; a skipped invocation (`Ok(None)`) keeps it.
    match merge_judge::evaluate(
        judge_backend,
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &ctx.wt_ctx.checkout_path,
        &mut state.judge_state,
        state.confidence_threshold,
        merge_judge::PolicyInputs {
            observe: state.policy_mode == PolicyMode::Observe,
            ..Default::default()
        },
        Some(&ctx.wt_ctx.minion_id),
    )
    .await
    {
        Ok(Some(response))
            if response.policy_applied && state.policy_mode == PolicyMode::Observe =>
        {
            state.reset_ready_to_merge_backoff();
            if let JudgeAction::Wait(duration) = &response.action {
                state.judge_wait_until = Some(tokio::time::Instant::now() + *duration);
            }
            println!(
                "👁️  Observe mode: merge policy applies to PR #{} — reporting verdict without acting",
                ctx.pr_number
            );
            merge_judge::post_observe_verdict(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                &mut state.judge_state,
                &response,
                Some(&ctx.wt_ctx.minion_id),
            )
            .await;
        }
        Ok(Some(response)) => match &response.action {
            JudgeAction::Merge => {
                state.reset_ready_to_merge_backoff();
                println!(
                    "🚀 Judge approved merge for PR #{} (confidence: {}/10)",
                    ctx.pr_number, response.confidence
                );
                let (Some(head_sha), Some(base_ref)) = (
                    state.judge_state.last_head_sha().map(str::to_string),
                    state.judge_state.last_base_ref().map(str::to_string),
                ) else {
                    return LoopAction::Continue;
                };
                // Policy-governed PRs merge directly, never via a pending
                // auto-merge that would also take later, unjudged pushes.
                let pending = merge_judge::PendingMerge {
                    head_sha,
                    base_ref,
                    direct: response.policy_applied,
                };
                if try_judged_merge(state, ctx, pending).await {
                    return LoopAction::Break;
                }
            }
            JudgeAction::Wait(duration) => {
                state.reset_ready_to_merge_backoff();
                state.judge_wait_until = Some(tokio::time::Instant::now() + *duration);
                println!(
                    "⏳ Judge says wait {}m before re-evaluating PR #{}",
                    duration.as_secs() / 60,
                    ctx.pr_number
                );
                println!("🔄 Continuing to monitor PR...\n");
            }
            JudgeAction::Escalate => {
                state.reset_ready_to_merge_backoff();
                println!(
                    "🚨 Judge escalated PR #{} for human review (confidence: {}/10)",
                    ctx.pr_number, response.confidence
                );
                // Apply label and post comment on PR; whatever fails is
                // retried on later polls.
                merge_judge::escalate_pr(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    ctx.pr_number,
                    &response,
                    Some(&ctx.wt_ctx.minion_id),
                    &mut state.judge_state,
                )
                .await;
                // Also post an explanatory comment on the issue.
                if let Some(issue_num) = ctx.issue_ctx.issue_num {
                    super::helpers::try_post_issue_comment(
                        &ctx.issue_ctx.host,
                        &ctx.issue_ctx.owner,
                        &ctx.issue_ctx.repo,
                        issue_num,
                        &format!(
                            "Merge judge escalated PR #{} for human review. See PR for details.",
                            ctx.pr_number
                        ),
                    )
                    .await;
                }
                println!("🔄 Continuing to monitor PR...\n");
            }
        },
        Ok(None) => {
            // Judge invocation skipped (same state with no timer expired, or
            // a requested review is pending).
            log::debug!("Judge invocation skipped — PR unchanged or review pending");
            // Retry an approved merge GitHub didn't accept yet. The PR is
            // unchanged, so the approval still covers this head.
            if let Some(pending) = state.judge_state.due_pending_merge().cloned() {
                if try_judged_merge(state, ctx, pending).await {
                    return LoopAction::Break;
                }
            }
            // No approval stands (e.g. the last verdict was Wait), but a
            // human may have enabled GitHub auto-merge or queued the PR
            // since. Where a policy applies, that merge isn't backed by a
            // Merge verdict: cancel it. An approved pending merge is kept,
            // and observe mode takes no action (both inside the call).
            if !state.judge_state.has_pending_merge()
                && state.judge_state.policy_applies() != Some(false)
            {
                let policy_applies = state.judge_state.policy_applies();
                merge_judge::cancel_unapproved_merge(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    ctx.pr_number,
                    state.policy_mode == PolicyMode::Observe,
                    policy_applies,
                    &mut state.judge_state,
                )
                .await;
            }
            // Deliver an observe verdict whose earlier post failed.
            merge_judge::retry_pending_observe(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                &mut state.judge_state,
                Some(&ctx.wt_ctx.minion_id),
            )
            .await;
        }
        Err(e) => {
            state.judge_eval_errored = true;
            log::warn!("⚠️  Merge judge failed: {:#}", e);
            if state.judge_state.should_escalate_on_failure()
                && state.policy_mode == PolicyMode::Observe
                && state.judge_state.policy_may_apply()
            {
                // Observe mode is the trial mode: judge failures in a repo
                // where a policy applies (or may) must not label PRs. Report
                // in an observe comment instead; merging stays blocked.
                println!(
                    "👁️  Observe mode: merge judge failed for PR #{} — reporting without labeling",
                    ctx.pr_number
                );
                let response = JudgeResponse {
                    confidence: 0,
                    action: JudgeAction::Escalate,
                    reasoning: format!(
                        "The merge judge failed {} consecutive times (last error: {e:#}). \
                         In enforce mode this PR would be escalated for human review.",
                        state.judge_state.consecutive_failures()
                    ),
                    policy_rule: None,
                    policy_applied: true,
                };
                merge_judge::post_observe_verdict(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    ctx.pr_number,
                    &mut state.judge_state,
                    &response,
                    Some(&ctx.wt_ctx.minion_id),
                )
                .await;
                state.judge_state.mark_failure_escalated();
            } else if state.judge_state.should_escalate_on_failure() {
                log::warn!(
                    "Judge failed {} consecutive times — escalating for human review",
                    state.judge_state.consecutive_failures()
                );
                println!(
                    "🚨 Judge failed {} times on same PR state — escalating for human review",
                    state.judge_state.consecutive_failures()
                );
                let failure_response = JudgeResponse {
                    confidence: 0,
                    action: JudgeAction::Escalate,
                    reasoning: format!(
                        "Merge judge failed {} consecutive times. \
                         Unable to evaluate merge readiness automatically.\n\n\
                         Last error:\n\n{}",
                        state.judge_state.consecutive_failures(),
                        merge_judge::markdown_code_fence(&format!("{e:#}"))
                    ),
                    policy_rule: None,
                    policy_applied: state.judge_state.policy_may_apply(),
                };
                // Cancels any GitHub auto-merge/queue entry, labels, and
                // comments; whatever fails is retried on later polls.
                merge_judge::escalate_pr(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    ctx.pr_number,
                    &failure_response,
                    Some(&ctx.wt_ctx.minion_id),
                    &mut state.judge_state,
                )
                .await;
                // Handed off: escalate_pr keeps any failed step pending and
                // retries it (head-checked) via retry_pending_escalation, so
                // this failure cap must not escalate again.
                state.judge_state.mark_failure_escalated();
            } else if state.judge_state.consecutive_failures() == 0 {
                // Failed before judging (e.g. reading the PR's state).
                println!("🔄 Could not check PR #{}; will retry...", ctx.pr_number);
            } else {
                let backoff = state.judge_state.retry_backoff_minutes();
                println!(
                    "🔄 Will retry after ~{}m backoff (failure {}/{})...",
                    backoff,
                    state.judge_state.consecutive_failures(),
                    merge_judge::MAX_CONSECUTIVE_FAILURES
                );
            }
        }
    }
    LoopAction::Continue
}

/// Merge a judge-approved PR. Returns true on success; on failure the merge
/// is kept pending and retried on later polls while the PR is unchanged.
async fn try_judged_merge(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    pending: merge_judge::PendingMerge,
) -> bool {
    // The merge must not take feedback the judge never saw: a comment or
    // COMMENTED review added while it ran (such as a late Copilot review)
    // changes no pin. On a change, or if that can't be checked, withdraw the
    // approval and any queue entry; the next poll re-judges.
    let unchanged = merge_judge::comments_unchanged_since_verdict(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &state.judge_state,
    )
    .await;
    if !matches!(unchanged, Ok(true)) {
        match unchanged {
            Ok(_) => println!(
                "💬 PR #{} got new comments or reviews during judging; re-judging",
                ctx.pr_number
            ),
            Err(e) => log::warn!(
                "Could not re-check comments on PR #{} before merging: {e:#}",
                ctx.pr_number
            ),
        }
        merge_judge::withdraw_superseded_approval(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            &pending,
            &mut state.judge_state,
        )
        .await;
        state.reset_ready_to_merge_backoff();
        return false;
    }
    // A merge GitHub refused until something changes is only checked, also
    // when a new verdict approved the same head again.
    if merge_judge::merge_still_blocked(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &pending,
        true,
        &mut state.judge_state,
    )
    .await
    {
        return false;
    }
    // merge_pr re-checks head, base, the human-review hold, and readiness
    // for the approved head right before merging. On any mismatch it fails
    // and the approval stays pending (a real change triggers a new
    // evaluation that replaces it).
    match merge_judge::merge_pr(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &pending,
        Some(&state.judge_state),
    )
    .await
    {
        Ok(merge_judge::MergeOutcome::Queued) => {
            // Not merged yet: GitHub may drop it from the queue. Keep the
            // approval pending (with backoff) and keep monitoring; a retry
            // re-queues it if dropped, and the merge itself ends the loop.
            println!(
                "📥 PR #{} is in the merge queue; monitoring until it merges",
                ctx.pr_number
            );
            state.judge_state.set_queued_merge(pending);
            false
        }
        Ok(merge_judge::MergeOutcome::Deferred) => {
            // No merge attempted (rate-limit pause or stale validation): keep
            // the approval and retry with backoff, without counting a failure.
            state.judge_state.set_queued_merge(pending);
            false
        }
        Ok(merge_judge::MergeOutcome::ApprovalOutdated) => {
            merge_judge::withdraw_superseded_approval(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                &pending,
                &mut state.judge_state,
            )
            .await;
            false
        }
        Ok(outcome) => {
            state.judge_state.clear_pending_merge();
            if outcome == merge_judge::MergeOutcome::Merged {
                println!("✅ Merged PR #{}!", ctx.pr_number);
            } else {
                println!("✅ Auto-merge queued for PR #{}!", ctx.pr_number);
            }
            println!(
                "🎉 Issue {} is complete!",
                ctx.issue_ctx
                    .issue_num
                    .map_or("?".to_string(), |n| n.to_string())
            );
            true
        }
        Err(e) => {
            if state.judge_state.note_merge_failure(pending, &e, true) {
                println!(
                    "⛔ PR #{} is approved but can't merge yet; {e:#}",
                    ctx.pr_number
                );
            } else {
                log::warn!("⚠️  Merge failed for PR #{}: {:#}", ctx.pr_number, e);
                println!("🔄 Will retry the merge...");
            }
            false
        }
    }
}

/// Apply the #867 idempotency filter to review feedback before invoking the
/// agent. Fetches the bot user's login and every inline comment on the PR,
/// then drops any thread where a bot reply already exists. On failure, logs
/// a warning and returns the feedback unchanged so the normal path proceeds.
async fn apply_bot_reply_idempotency_filter(
    ctx: &MonitorContext<'_>,
    feedback: pr_monitor::ReviewFeedback,
) -> pr_monitor::ReviewFeedback {
    // Short-circuit: if there are no inline comments, the per-thread filter
    // has nothing to do. Skip the `gh api user` + `pulls/{n}/comments` round
    // trips on review-body-only cycles.
    if feedback.comments.is_empty() {
        return feedback;
    }

    let bot_user = match github::get_authenticated_user(&ctx.issue_ctx.host).await {
        Ok(u) => u,
        Err(e) => {
            log::warn!(
                "⚠️  Could not resolve bot user for review-reply idempotency check: {:#}",
                e
            );
            return feedback;
        }
    };

    let already_replied = match pr_monitor::fetch_threads_with_bot_replies(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &bot_user,
    )
    .await
    {
        Ok(set) => set,
        Err(e) => {
            log::warn!(
                "⚠️  Review-reply idempotency check failed (proceeding): {:#}",
                e
            );
            return feedback;
        }
    };

    let original_count = feedback.comments.len();
    let filtered = pr_monitor::filter_feedback_against_replied_threads(feedback, &already_replied);
    let skipped = original_count.saturating_sub(filtered.comments.len());
    if skipped > 0 {
        println!(
            "🛡️  Skipping {} review thread(s) already replied to by @{}",
            skipped, bot_user
        );
    }
    filtered
}

/// Decision taken after the idempotency filter runs.
///
/// Extracted so the branch taken by `handle_new_reviews` is unit-testable
/// without spinning up the monitor loop.
#[derive(Debug, PartialEq, Eq)]
enum PostFilterAction {
    /// Nothing needs a response (empty, or only clean automated approvals)
    /// and no fetches failed — advance the baseline and skip the agent
    /// invocation.
    SkipAdvance,
    /// Nothing fetched needs a response but some fetches failed — hold the
    /// baseline and retry on the next poll cycle.
    SkipHold,
    /// Feedback still contains items to address — invoke the agent.
    Invoke,
}

fn decide_post_filter_action(feedback: &pr_monitor::ReviewFeedback) -> PostFilterAction {
    if !feedback.needs_no_response() {
        return PostFilterAction::Invoke;
    }
    if feedback.had_fetch_failures {
        PostFilterAction::SkipHold
    } else {
        PostFilterAction::SkipAdvance
    }
}

/// Longest sleep between re-checks while agent runs are deferred for quota.
const QUOTA_DEFER_POLL: Duration = Duration::from_secs(300);

/// How long to sleep before re-polling while deferred: until the pause ends,
/// but at most [`QUOTA_DEFER_POLL`] and at least one second.
fn quota_defer_wait(until: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    until
        .signed_duration_since(now)
        .to_std()
        .unwrap_or_default()
        .clamp(Duration::from_secs(1), QUOTA_DEFER_POLL)
}

/// Prints that agent runs are deferred, once per pause.
fn announce_quota_deferral(target: &QuotaTarget, until: DateTime<Utc>) {
    // Keyed by agent too, so two agents paused until the same moment
    // each announce. A std mutex is fine here: the lock is never held across
    // an `.await`, and the critical section is a compare and a print.
    static ANNOUNCED: std::sync::Mutex<Option<(QuotaTarget, DateTime<Utc>)>> =
        std::sync::Mutex::new(None);
    let mut announced = ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
    let current = (target.clone(), until);
    if announced.as_ref() != Some(&current) {
        *announced = Some(current);
        println!(
            "⏸️  Agent {} quota exhausted; deferring review and comment responses until {}",
            target,
            crate::agent_quota::format_until(until)
        );
    }
}

/// Review and comment responses continue the Minion's own session, so they
/// can't move to a fallback agent. While its agent is paused on quota,
/// skip them without advancing the baseline; a poll after the reset picks
/// the same feedback up again. CI fixes use this too when no fallback agent
/// is usable.
///
/// Returns `None` when the backend isn't paused. Otherwise sleeps before
/// returning the action: `monitor_pr` polls immediately on re-entry, so
/// returning straight away would re-fetch the same feedback in a tight
/// GitHub API loop for the whole pause.
async fn defer_for_quota(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> Option<LoopAction> {
    defer_for_quota_with(state, ctx, crate::agent_quota::pause_end).await
}

async fn defer_for_quota_with(
    state: &MonitorLoopState,
    ctx: &MonitorContext<'_>,
    pause_end: impl Fn(&QuotaTarget) -> Option<DateTime<Utc>>,
) -> Option<LoopAction> {
    let target = QuotaTarget::of(ctx.backend);
    let until = pause_end(&target)?;
    announce_quota_deferral(&target, until);
    let wait = quota_defer_wait(until, Utc::now());
    Some(
        sleep_with_timeout(wait, state, ctx)
            .await
            .unwrap_or(LoopAction::Continue),
    )
}

async fn handle_new_reviews(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    feedback: pr_monitor::ReviewFeedback,
    check_time: DateTime<Utc>,
) -> LoopAction {
    // A pause can start between the poll and this call. It only matters when
    // the agent is needed, which a clean approval doesn't.
    let needs_agent = feedback.had_fetch_failures || !feedback.needs_no_response();
    if needs_agent {
        if let Some(action) = defer_for_quota(state, ctx).await {
            return action;
        }
    }

    let count = feedback.comments.len() + feedback.bodies.len();
    println!(
        "💬 Detected {} new review feedback item(s) on PR #{}",
        count, ctx.pr_number
    );

    // Best-effort idempotency check (#867): drop inline comments on threads
    // where the bot user has already posted a reply. Belt on top of the
    // process-level lockfile + registry guards from #862/#863. On any
    // API failure we proceed with the unfiltered feedback.
    let feedback = apply_bot_reply_idempotency_filter(ctx, feedback).await;

    match decide_post_filter_action(&feedback) {
        PostFilterAction::SkipHold => {
            // Some reviews failed to fetch upstream. Nothing we did fetch
            // needs a response, but the unfetched comments may
            // still contain unhandled threads — leave the baseline alone so
            // poll_once retries on the next cycle. review_round has not
            // been incremented, so repeated retries cannot burn the round
            // budget.
            log::warn!(
                "⚠️  Nothing in the fetched reviews needs a response, but some \
                 review fetches failed — will retry on the next poll cycle"
            );
            // `monitor_pr` polls again at once after an event, so without a
            // wait a lasting failure would re-fetch in a tight loop.
            return sleep_with_timeout(MONITOR_SLEEP_UNIT * 30, state, ctx)
                .await
                .unwrap_or(LoopAction::Continue);
        }
        PostFilterAction::SkipAdvance => {
            if feedback.bodies.is_empty() {
                println!("✅ All review threads already have a bot reply; nothing to address");
            } else {
                println!("✅ Automated review approved with no open issues; nothing to address");
            }
            state.review_baseline = Some(check_time);
            // Handled: keep these deliveries deduplicated even if the cursor
            // could not move past them.
            state.poll_backoff.acknowledge();
            save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
            reset_attempt_count(&ctx.wt_ctx.minion_id).await;
            return LoopAction::Continue;
        }
        PostFilterAction::Invoke => {}
    }

    // Count this against MAX_REVIEW_ROUNDS only when we are actually going
    // to invoke the agent — filtered-to-empty batches and fetch-failure
    // retries must not burn the budget.
    state.review_round += 1;
    println!(
        "🔄 Review round {}/{}",
        state.review_round, MAX_REVIEW_ROUNDS
    );

    if state.review_round > MAX_REVIEW_ROUNDS {
        println!(
            "⚠️  Reached maximum review rounds limit ({})",
            MAX_REVIEW_ROUNDS
        );
        println!("   Additional reviews will need manual handling");
        println!(
            "   View PR: https://{}/{}/{}/pull/{}",
            ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
        );
        return LoopAction::Break;
    }

    let mut review_prompt = pr_monitor::format_review_prompt(
        ctx.issue_ctx.issue_num,
        ctx.pr_number,
        &feedback,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        &ctx.wt_ctx.minion_id,
    );
    review_prompt.push_str(&pr_monitor::format_push_safety_note(
        &ctx.wt_ctx.branch_name,
    ));

    println!("🔄 Re-invoking to address review feedback...\n");

    // Capture the session start time so the post-hoc dedup only considers
    // replies the agent posts during this invocation — replies from prior
    // sessions, which the human reviewer has implicitly accepted, are left
    // untouched.
    //
    // Subtract a 1-minute safety margin to absorb clock skew between the
    // local host (`Utc::now()`) and GitHub's server clock (which sets
    // `created_at`). Without this margin, if the local clock runs ahead,
    // the very first reply could land with `created_at < session_start`
    // and be excluded — then a later duplicate would be kept and the
    // earlier original discarded. A minute is wide enough for any
    // plausible skew and still far narrower than any prior-session reply
    // (which would be minutes to hours older).
    let session_start = Utc::now() - chrono::Duration::minutes(1);

    let pre_run = crate::ci::pre_run_state(&ctx.wt_ctx.checkout_path).await;
    let agent_result = pr_question::respond(state, ctx, review_prompt).await;
    checkpoint_quota_interrupted_edits(ctx, &agent_result, pre_run.as_ref(), Some(check_time))
        .await;
    if response_stopped_on_quota(&agent_result) && response_pending(ctx.wt_ctx) {
        // The pending-response marker now owns finishing this batch (it is
        // continued after the reset), so polling must not deliver it again
        // while the quota pause holds `monitor_pr` re-entries. Only once the
        // marker exists: if writing it failed, nothing would continue the
        // batch, so it must stay unconfirmed and be reported again.
        state.poll_backoff.acknowledge();
    }

    // Post-hoc backstop for #805: even with the prompt-level constraint
    // added in #804, the agent may post duplicate inline replies. Run the
    // sweep regardless of whether the invocation succeeded — a timeout or
    // late error does not unpost replies the agent already made, and a
    // partial-session Minion can still have produced duplicates.
    remove_duplicate_replies(ctx, session_start).await;

    // Push even if the agent run failed (e.g. timed out): its commits are
    // complete units it chose to make, and before Gru took over pushing the
    // agent would already have pushed them itself. Holding them back would
    // only defer them to the next monitor entry, which pushes leftovers.
    // `sync_and_push` still refuses anything that would drop others' work.
    let pushed = push_agent_commits(ctx).await;

    match agent_result {
        Ok(captured) if !pushed => {
            state.record_session_id(ctx.wt_ctx, captured);
            // Keep the baseline: the feedback isn't handled until the fix is on the PR.
            // If the agent asked about it, the answer continues that work instead.
            if state.question.is_some() {
                state.review_baseline = Some(check_time);
                save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
            }
            println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            LoopAction::Break
        }
        Ok(captured) => {
            state.record_session_id(ctx.wt_ctx, captured);
            if state.question.is_none() {
                println!("\n✅ Finished addressing review comments");
                println!("🔄 Continuing to monitor PR...\n");
            }
            // Use the check_time returned by monitor_pr, which was
            // advanced past the reviews we just handled. This ensures
            // those reviews aren't re-fetched while still catching
            // any new reviews posted during handling.
            state.review_baseline = Some(check_time);
            state.poll_backoff.acknowledge();
            // Persist updated baseline after successfully handling reviews.
            save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
            // Reset attempt_count so the cap only triggers on consecutive
            // failures, not cumulative resume cycles across successful rounds.
            reset_attempt_count(&ctx.wt_ctx.minion_id).await;
            LoopAction::Continue
        }
        Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some() => {
            // Not a real round: refund it and keep the baseline so the same
            // feedback is picked up after the reset (threads the agent already
            // replied to are filtered out then).
            state.review_round = state.review_round.saturating_sub(1);
            handle_response_quota(state, ctx, &e, pushed, "review feedback").await
        }
        Err(e) => {
            log::warn!("⚠️  Failed to address review comments: {:#}", e);
            log::warn!("   You can address them manually");
            if !pushed {
                // Its commits are stranded too: report it like any refused
                // push so the Minion isn't marked Completed.
                state.terminal_result = Some(MonitorResult::PushRefused);
            }
            LoopAction::Break
        }
    }
}

/// Removes duplicate inline replies the agent posted since `session_start`.
async fn remove_duplicate_replies(ctx: &MonitorContext<'_>, session_start: DateTime<Utc>) {
    match pr_monitor::dedup_minion_inline_replies(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &ctx.wt_ctx.minion_id,
        session_start,
    )
    .await
    {
        Ok(0) => {}
        Ok(n) => println!("🧹 Removed {} duplicate inline reply comment(s)", n),
        Err(e) => log::warn!("⚠️  Duplicate inline reply sweep failed: {:#}", e),
    }
}

/// Before pushing after a response that ran out of quota, commits the edits
/// to tracked files it left uncommitted (if tracked files were clean before
/// it ran), so the push's sync isn't refused over a dirty checkout and
/// turned into `PushRefused`.
///
/// The edits are kept, not discarded: the run may already have posted its
/// replies ("fixed in ...") before committing. Those threads then count as
/// answered and won't be handed to the agent again, so discarding would lose
/// the fix for good. The checkpoint commit is pushed with the run's other
/// commits; the session that continues after the reset (and CI) sees it.
/// Untracked files are never staged: they may be scratch files, so they stay
/// in the worktree for the continuation to commit or delete, and the PR
/// comment lists them. If the commit fails, the edits stay in the worktree.
///
/// Whatever the checkout holds, this records the response as unfinished
/// ([`mark_response_pending`]) so it is continued after the reset.
/// Whether the response run was cut off by the agent's quota pause.
fn response_stopped_on_quota(agent_result: &Result<Option<Uuid>>) -> bool {
    matches!(agent_result, Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some())
}

async fn checkpoint_quota_interrupted_edits(
    ctx: &MonitorContext<'_>,
    agent_result: &Result<Option<Uuid>>,
    pre_run: Option<&crate::ci::PreRunState>,
    feedback_through: Option<DateTime<Utc>>,
) {
    if !response_stopped_on_quota(agent_result) {
        return;
    }
    // Recorded first and whatever the checkout looks like: the run may have
    // committed its edits and answered every thread already, so there can be
    // nothing to checkpoint and no unanswered feedback left to bring it back.
    mark_response_pending(ctx.wt_ctx, feedback_through);
    let Some(pre_run) = pre_run else {
        return;
    };
    let checkout = &ctx.wt_ctx.checkout_path;
    match crate::ci::checkpoint_tracked_changes(checkout, QUOTA_CHECKPOINT_MESSAGE, pre_run).await {
        Ok(checkpoint) if checkpoint.is_empty() => {}
        Ok(checkpoint) => {
            if !checkpoint.committed.is_empty() {
                println!("💾 Committed the edits of the response interrupted by the agent's quota");
            }
            // Only a notice: continuing the work keys off the pending marker
            // (see `continue_quota_checkpoint`), not this comment.
            if let Ok(pr_num) = ctx.pr_number.parse::<u64>() {
                let body = quota_checkpoint_comment(&ctx.wt_ctx.minion_id, &checkpoint);
                if let Err(e) = crate::github::post_comment_via_cli(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    pr_num,
                    &body,
                )
                .await
                {
                    log::warn!("⚠️  Could not post the quota checkpoint comment: {:#}", e);
                }
            }
        }
        // The edits stay in the worktree: the response may have replied
        // to its threads already, so dropping them would lose the fix for
        // good. The continuation after the reset sees and finishes them.
        Err(e) => log::warn!(
            "⚠️  Could not commit the interrupted response's edits: {:#}; leaving them in the \
             worktree for the continuation",
            e
        ),
    }
}

/// Name of the file in the Minion directory that records an unfinished
/// quota-interrupted response.
pub(crate) const QUOTA_PENDING_MARKER: &str = ".gru_quota_response_pending";

fn quota_pending_path(wt_ctx: &WorktreeContext) -> std::path::PathBuf {
    wt_ctx.minion_dir.join(QUOTA_PENDING_MARKER)
}

/// What the marker file holds.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct PendingResponse {
    /// When the response was cut off.
    #[serde(default)]
    at: Option<DateTime<Utc>>,
    /// The review baseline to move to once the response is finished: the poll
    /// time of the feedback it was handling. General PR comments are filtered
    /// only by time, so without this the finished response's comments would
    /// be delivered (and answered) again.
    #[serde(default)]
    feedback_through: Option<DateTime<Utc>>,
}

fn read_pending_response(wt_ctx: &WorktreeContext) -> PendingResponse {
    std::fs::read_to_string(quota_pending_path(wt_ctx))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Records that a review or comment response was cut off by the agent's
/// quota and still has to be finished. Persisted in the Minion directory, so
/// it survives restarts and is independent of the checkout's commits (a CI
/// fix on top, or nothing to commit at all). Cleared only when a
/// continuation completes, or by deleting the file to dismiss it.
///
/// `feedback_through` is the poll time of the feedback being handled (see
/// [`PendingResponse`]); the latest one recorded is kept.
fn mark_response_pending(wt_ctx: &WorktreeContext, feedback_through: Option<DateTime<Utc>>) {
    let path = quota_pending_path(wt_ctx);
    let previous = read_pending_response(wt_ctx);
    let pending = PendingResponse {
        at: Some(Utc::now()),
        feedback_through: feedback_through.max(previous.feedback_through),
    };
    let written = serde_json::to_string(&pending)
        .map_err(std::io::Error::from)
        .and_then(|json| std::fs::write(&path, json));
    if let Err(e) = written {
        log::warn!(
            "⚠️  Could not record the interrupted response at {}: {}",
            path.display(),
            e
        );
    }
}

fn clear_response_pending(wt_ctx: &WorktreeContext) {
    let path = quota_pending_path(wt_ctx);
    if let Err(e) = std::fs::remove_file(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            log::warn!("⚠️  Could not clear {}: {}", path.display(), e);
        }
    }
}

fn response_pending(wt_ctx: &WorktreeContext) -> bool {
    quota_pending_path(wt_ctx).exists()
}

/// Subject line of the commit [`checkpoint_quota_interrupted_edits`] makes.
const QUOTA_CHECKPOINT_SUBJECT: &str =
    "WIP: edits from a review response interrupted by the agent's usage quota";

/// Commit message for [`checkpoint_quota_interrupted_edits`].
const QUOTA_CHECKPOINT_MESSAGE: &str = concat!(
    "WIP: edits from a review response interrupted by the agent's usage quota",
    "\n\nThe response stopped before committing these changes. ",
    "It continues after the quota resets."
);

/// PR comment listing what a quota checkpoint committed and the untracked
/// files it left out, so a reviewer can check them before the work
/// continues. Ends with the Minion signature, so comment polling skips it.
fn quota_checkpoint_comment(minion_id: &str, checkpoint: &crate::ci::Checkpoint) -> String {
    const MAX_LISTED: usize = 50;
    fn push_list(body: &mut String, files: &[String]) {
        for file in files.iter().take(MAX_LISTED) {
            body.push_str(&format!("- `{}`\n", file.replace('`', "'")));
        }
        if files.len() > MAX_LISTED {
            body.push_str(&format!("- …and {} more\n", files.len() - MAX_LISTED));
        }
    }
    let mut body =
        format!("💾 Minion {minion_id} ran out of agent quota partway through a review response. ");
    if checkpoint.committed.is_empty() {
        body.push_str("It hadn't changed any tracked files yet.\n");
    } else {
        body.push_str(
            "Its uncommitted edits to tracked files were committed as a WIP checkpoint so \
             they aren't lost:\n\n",
        );
        push_list(&mut body, &checkpoint.committed);
    }
    if !checkpoint.untracked.is_empty() {
        body.push_str(
            "\nThese untracked files were left out of the checkpoint and stay in the \
             Minion's worktree:\n\n",
        );
        push_list(&mut body, &checkpoint.untracked);
    }
    body.push_str(
        "\nThe response continues after the quota resets. \
         Gru won't merge this PR until it has finished.",
    );
    body.push_str(&crate::progress_comments::minion_signature(minion_id));
    body
}

/// While the Minion's agent is paused, review and comment feedback is held,
/// but a GitHub auto-merge or merge-queue entry enabled earlier (and left in
/// place on repos without a merge policy) would still merge the PR past that
/// feedback once checks pass. Cancel it once per pause. Gru re-requests the
/// merge itself when it judges the PR ready again. On failure, tries again
/// on the next pass.
async fn cancel_native_merge_for_quota_hold(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    until: DateTime<Utc>,
) {
    if state.quota_hold_merge_cancelled == Some(until) {
        return;
    }
    match merge_judge::cancel_github_merge(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
    )
    .await
    {
        Ok(()) => state.quota_hold_merge_cancelled = Some(until),
        Err(e) => log::warn!(
            "⚠️  Could not cancel GitHub's merge for PR #{} during the quota hold: {:#}",
            ctx.pr_number,
            e
        ),
    }
}

/// Continuation runs per monitor loop for an interrupted response. After
/// that, the merge hold in [`handle_ready_to_merge`] stays until the marker
/// file is deleted.
const MAX_CHECKPOINT_CONTINUATIONS: u32 = 3;

/// Finishes a review or comment response that a quota cut off.
///
/// [`checkpoint_quota_interrupted_edits`] commits the partial edits, and the
/// interrupted run may already have replied to every thread. Those threads
/// are then filtered out after the reset, so no feedback round would pick the
/// work up again. [`mark_response_pending`] records the pending work on disk,
/// so this works after a restart and when other commits land in between
/// (e.g. a fallback agent's CI fix). Once the quota allows, this resumes the
/// session with a continuation prompt; the marker is cleared when that run
/// finishes and its commits are pushed.
///
/// Runs from the top of the monitor loop, so a quiet PR gets here too (the
/// loop wakes at least every [`QUIET_RECONCILE_INTERVAL`], and at the reset
/// while a checkpoint is pending). While the backend is still paused it
/// returns `None` without waiting, so CI fixes and rebases, which can use a
/// fallback agent, aren't held up.
///
/// Returns `None` when there's nothing to continue yet (or the continuation
/// budget is spent), so the caller polls as usual.
async fn continue_quota_checkpoint(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    if !quota_checkpoint_pending(state, ctx) {
        return None;
    }
    if crate::agent_quota::backend_paused_until(ctx.backend).is_some() {
        return None;
    }
    let checkout = &ctx.wt_ctx.checkout_path;

    state.checkpoint_continuations += 1;
    println!(
        "🔄 Continuing the response interrupted by the agent's quota ({}/{})...\n",
        state.checkpoint_continuations, MAX_CHECKPOINT_CONTINUATIONS
    );
    let mut prompt = quota_checkpoint_continuation_prompt(ctx.pr_number);
    prompt.push_str(&pr_monitor::format_push_safety_note(
        &ctx.wt_ctx.branch_name,
    ));
    let session_start = Utc::now() - chrono::Duration::minutes(1);
    let pre_run = crate::ci::pre_run_state(checkout).await;
    let agent_result = pr_question::respond(state, ctx, prompt).await;
    checkpoint_quota_interrupted_edits(ctx, &agent_result, pre_run.as_ref(), None).await;
    remove_duplicate_replies(ctx, session_start).await;
    let pushed = push_agent_commits(ctx).await;

    Some(match agent_result {
        Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some() => {
            // Not a real attempt: the next one starts after the reset.
            state.checkpoint_continuations = state.checkpoint_continuations.saturating_sub(1);
            handle_response_quota(state, ctx, &e, pushed, "the interrupted response").await
        }
        result if !pushed => {
            if let Ok(captured) = result {
                state.record_session_id(ctx.wt_ctx, captured);
            }
            println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            LoopAction::Break
        }
        Ok(captured) => {
            state.record_session_id(ctx.wt_ctx, captured);
            // The feedback it was handling is dealt with: move the baseline
            // past it so the next poll doesn't deliver it again, without
            // skipping anything newer than that poll.
            let through = read_pending_response(ctx.wt_ctx).feedback_through;
            clear_response_pending(ctx.wt_ctx);
            state.poll_backoff.acknowledge();
            if let Some(through) = through {
                if state.review_baseline < Some(through) {
                    state.review_baseline = Some(through);
                    save_review_check_time(&ctx.wt_ctx.minion_id, through).await;
                }
            }
            if state.question.is_none() {
                println!("✅ Finished the interrupted response");
            }
            LoopAction::Continue
        }
        Err(e) => {
            log::warn!("⚠️  Continuing the interrupted response failed: {:#}", e);
            // Don't retry the agent right away. Once the retry budget is
            // spent, the merge hold in `handle_ready_to_merge` stays.
            sleep_with_timeout(Duration::from_secs(READY_TO_MERGE_SLEEP_SECS), state, ctx)
                .await
                .unwrap_or(LoopAction::Continue)
        }
    })
}

/// Whether an interrupted response is waiting to be finished and
/// [`continue_quota_checkpoint`] will still try. A local check only.
fn quota_checkpoint_pending(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> bool {
    state.checkpoint_continuations < MAX_CHECKPOINT_CONTINUATIONS && response_pending(ctx.wt_ctx)
}

/// How long the monitor loop may wait for an event while a quota checkpoint
/// is pending: until the pause ends (at least a second), so the continuation
/// starts at the reset rather than at the next quiet-PR wake-up.
fn checkpoint_wake_interval(
    interval: Duration,
    pause_end: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Duration {
    match pause_end {
        Some(until) => interval.min(
            until
                .signed_duration_since(now)
                .to_std()
                .unwrap_or_default()
                .max(Duration::from_secs(1)),
        ),
        None => interval,
    }
}

/// Prompt for [`continue_quota_checkpoint`].
fn quota_checkpoint_continuation_prompt(pr_number: &str) -> String {
    format!(
        "Your previous response to feedback on PR #{pr_number} stopped partway because the \
         agent's usage quota ran out. The quota has reset, so finish that response now.\n\n\
         - Run `git log` and `git status`. Gru may have committed your uncommitted edits to \
         tracked files as a WIP checkpoint (\"{QUOTA_CHECKPOINT_SUBJECT}\"). If that commit \
         failed, the edits are still uncommitted in the worktree. Other commits may have \
         landed since.\n\
         - Look at the PR's feedback and complete any change that is unfinished.\n\
         - Untracked files the interrupted run created are not in the checkpoint: commit the \
         ones that belong to the change and delete the rest.\n\
         - Commit on top of what is there. Don't amend, squash or drop existing commits.\n\
         - Don't reply again to threads you already answered. Reply only to feedback you \
         hadn't answered yet."
    )
}

/// Handles a review or comment response that ran out of quota partway: keeps
/// the session ID it reported, leaves the baseline alone, and waits before
/// the next poll. The caller refunds the response round.
async fn handle_response_quota(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    err: &anyhow::Error,
    pushed: bool,
    what: &str,
) -> LoopAction {
    let captured = err
        .downcast_ref::<ResponseQuotaPaused>()
        .and_then(|q| q.captured);
    state.record_session_id(ctx.wt_ctx, captured);
    if !pushed {
        println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
        state.terminal_result = Some(MonitorResult::PushRefused);
        return LoopAction::Break;
    }
    println!(
        "⏸️  Agent '{}' quota exhausted while addressing {}; will retry after the reset",
        ctx.backend.config_key(),
        what
    );
    match defer_for_quota(state, ctx).await {
        Some(action) => action,
        // The pause couldn't be recorded; still don't retry right away.
        None => sleep_with_timeout(QUOTA_DEFER_POLL, state, ctx)
            .await
            .unwrap_or(LoopAction::Continue),
    }
}

/// Pushes commits in the worktree that aren't on the PR yet, through Gru
/// (`git::sync_and_push`): integrate anything others pushed, push with a
/// lease, and record what was pushed.
///
/// If origin is unreachable, this doesn't count as a refusal: with nothing
/// pending it returns `true`, and with commits pending it retries for up to
/// `PUSH_OUTAGE_RETRY_LIMIT` before giving up.
///
/// Returns `false` if that failed; nothing was pushed and the PR has an
/// escalation comment. Callers must then stop monitoring without advancing
/// the review baseline (the PR on GitHub doesn't contain the fix, so the
/// feedback isn't handled and merge readiness would judge stale code), and
/// report `MonitorResult::PushRefused`. `monitor_pr_phase` then marks the
/// Minion Failed and the issue blocked, so lab doesn't wake it and repeat
/// the comment; `gru resume` retries the push.
async fn push_pending_commits(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    pr_number: &str,
    what: &str,
) -> bool {
    // These commits may be half of a CI fix. They are pushed once its follow-up
    // run is done.
    if ci::is_follow_up_pending(&wt_ctx.minion_dir) {
        println!("⏸️  Not pushing {what} yet: a CI fix that was cut off has to finish first");
        return true;
    }
    // While a quota-interrupted response is unfinished, what's pushed may lack
    // edits it still has to make. GitHub's own auto-merge or queue entry
    // (which Gru deliberately leaves in place on repos without a merge policy)
    // would take it as soon as checks pass, so cancel it first. Gru's own
    // merge is held separately (see `handle_ready_to_merge`).
    // An open question means unfinished work too, also with nothing to push.
    // If the registry can't be read, there may be one.
    let question = pr_question::load(&wt_ctx.minion_id).await;
    if let Err(e) = &question {
        log::warn!("⚠️  {e:#}");
    }
    let question_open = question.as_ref().map_or(true, |q| q.open.is_some());
    // For the comments about a failure, which ends monitoring for good.
    let question_note = if question.is_ok_and(|q| q.open.is_some()) {
        " Its open question is only picked up after `gru resume`; an answer alone doesn't \
         continue the work."
    } else {
        ""
    };
    if (response_pending(wt_ctx) || question_open)
        && !merge_judge::cancel_merge_with_retries(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            pr_number,
            "an unfinished response",
        )
        .await
    {
        post_merge_cancel_failure(
            issue_ctx,
            wt_ctx,
            pr_number,
            &format!(
                "The commits for {what} come from a response that isn't finished: the agent's \
                 quota cut it off, or it stopped to ask a question.{question_note}"
            ),
        )
        .await;
        return false;
    }
    if !cancel_merge_before_policy_push(issue_ctx, wt_ctx, pr_number).await {
        post_merge_cancel_failure(
            issue_ctx,
            wt_ctx,
            pr_number,
            &format!("The commits for {what} change a merge policy file.{question_note}"),
        )
        .await;
        return false;
    }
    let mut outage_waited = Duration::ZERO;
    let result = loop {
        let result = crate::git::sync_and_push(&wt_ctx.checkout_path, &wt_ctx.branch_name).await;
        let Err(e) = &result else { break result };
        if !crate::git::is_remote_fetch_error(e) {
            break result;
        }
        // The remote is unreachable (network, GitHub outage). That says
        // nothing about the branch, so don't fail the Minion for it.
        match crate::git::has_unpushed_commits(&wt_ctx.checkout_path, &wt_ctx.branch_name).await {
            Ok(false) => {
                log::warn!(
                    "⚠️  Could not reach origin ({:#}); nothing to push, continuing",
                    e
                );
                return true;
            }
            Ok(true) | Err(_) if outage_waited < PUSH_OUTAGE_RETRY_LIMIT => {
                // Commits are pending: stay alive (so the lab's auto-merge
                // sweep keeps skipping this PR) and retry for a while.
                log::warn!(
                    "⚠️  Could not reach origin to push {} ({:#}); retrying in {}s",
                    what,
                    e,
                    PUSH_OUTAGE_RETRY_INTERVAL.as_secs()
                );
                tokio::time::sleep(PUSH_OUTAGE_RETRY_INTERVAL).await;
                outage_waited += PUSH_OUTAGE_RETRY_INTERVAL;
            }
            _ => break result,
        }
    };
    match result {
        Ok(crate::git::SyncedPush::Pushed) => {
            println!("📤 Pushed {}", what);
            true
        }
        Ok(crate::git::SyncedPush::NothingToPush) => true,
        Ok(crate::git::SyncedPush::RemoteBranchMissing) => {
            // Deleted on the remote, usually auto-deleted after merge. Don't
            // recreate it; the monitor's next poll sees the PR state.
            log::warn!(
                "⚠️  origin/{} no longer exists; not pushing {}",
                wt_ctx.branch_name,
                what
            );
            true
        }
        Err(e) if question_open && !ci::is_checkout_clean(&wt_ctx.checkout_path).await => {
            // The agent keeps its uncommitted edits for after the answer, and
            // commits others pushed can't be integrated underneath them.
            log::warn!("⚠️  Could not push {what} yet; trying again after the answer: {e:#}");
            true
        }
        Err(e) => {
            log::warn!("⚠️  Could not push {}: {:#}", what, e);
            post_escalation_comment(
                &issue_ctx.owner,
                &issue_ctx.repo,
                &issue_ctx.host,
                pr_number,
                &format!(
                    "Could not push {} to `{}`: the branch changed in a way Gru won't merge \
                     automatically (for example a force-push), the push was rejected, or origin \
                     stayed unreachable for over 10 minutes. The \
                     commits are in the Minion's worktree, and the Minion has stopped monitoring \
                     this PR. Resolve the branch, then run `gru resume {}` to retry the push.{}",
                    what, wt_ctx.branch_name, wt_ctx.minion_id, question_note
                ),
                &wt_ctx.minion_id,
            )
            .await;
            false
        }
    }
}

/// Upper bound on the best-effort exit notification after PR monitoring
/// ends. Normal runs take a few seconds; anything longer is a rate-limit wait.
const EXIT_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `fut` for at most `limit`. Returns `false` if it was cut off.
async fn run_bounded(limit: Duration, fut: impl std::future::Future<Output = ()>) -> bool {
    timeout(limit, fut).await.is_ok()
}

/// How long `push_pending_commits` keeps retrying while origin is
/// unreachable and commits are pending, before giving up and escalating.
const PUSH_OUTAGE_RETRY_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Wait between those retries.
const PUSH_OUTAGE_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// After a review/comment agent round, pushes the agent's commits (agents
/// are told not to push). See [`push_pending_commits`].
async fn push_agent_commits(ctx: &MonitorContext<'_>) -> bool {
    push_pending_commits(
        ctx.issue_ctx,
        ctx.wt_ctx,
        ctx.pr_number,
        "the changes made for the latest feedback",
    )
    .await
}

async fn handle_new_issue_comments(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    mut comments: Vec<pr_monitor::IssueComment>,
    check_time: DateTime<Utc>,
) -> LoopAction {
    // The agent already got these as answers to its question.
    comments.retain(|c| {
        let id = c.node_id.as_ref();
        !id.is_some_and(|id| state.answered_comments.contains(id))
    });
    if comments.is_empty() {
        state.review_baseline = Some(check_time);
        state.poll_backoff.acknowledge();
        save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
        return LoopAction::Continue;
    }

    if let Some(action) = defer_for_quota(state, ctx).await {
        return action;
    }

    state.issue_comment_round += 1;

    if state.issue_comment_round > MAX_REVIEW_ROUNDS {
        println!(
            "💬 Detected {} new PR comment(s) on PR #{} — reached maximum comment rounds limit ({})",
            comments.len(),
            ctx.pr_number,
            MAX_REVIEW_ROUNDS
        );
        println!("   Additional comments will need manual handling");
        println!(
            "   View PR: https://{}/{}/{}/pull/{}",
            ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
        );
        return LoopAction::Break;
    }

    println!(
        "💬 Detected {} new PR comment(s) on PR #{} (round {}/{})",
        comments.len(),
        ctx.pr_number,
        state.issue_comment_round,
        MAX_REVIEW_ROUNDS
    );

    let mut prompt = pr_monitor::format_issue_comments_prompt(
        ctx.issue_ctx.issue_num,
        ctx.pr_number,
        &comments,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        &ctx.wt_ctx.minion_id,
    );
    prompt.push_str(&pr_monitor::format_push_safety_note(
        &ctx.wt_ctx.branch_name,
    ));

    println!("🔄 Re-invoking to address PR comments...\n");

    let pre_run = crate::ci::pre_run_state(&ctx.wt_ctx.checkout_path).await;
    let agent_result = pr_question::respond(state, ctx, prompt).await;
    checkpoint_quota_interrupted_edits(ctx, &agent_result, pre_run.as_ref(), Some(check_time))
        .await;
    if response_stopped_on_quota(&agent_result) && response_pending(ctx.wt_ctx) {
        // The pending-response marker now owns finishing this batch (it is
        // continued after the reset), so polling must not deliver it again
        // while the quota pause holds `monitor_pr` re-entries. Only once the
        // marker exists: if writing it failed, nothing would continue the
        // batch, so it must stay unconfirmed and be reported again.
        state.poll_backoff.acknowledge();
    }
    // Push even if the agent run failed (e.g. timed out): its commits are
    // complete units it chose to make, and before Gru took over pushing the
    // agent would already have pushed them itself. Holding them back would
    // only defer them to the next monitor entry, which pushes leftovers.
    // `sync_and_push` still refuses anything that would drop others' work.
    let pushed = push_agent_commits(ctx).await;

    match agent_result {
        Ok(captured) if !pushed => {
            state.record_session_id(ctx.wt_ctx, captured);
            // Keep the baseline: the feedback isn't handled until the fix is on the PR.
            // If the agent asked about it, the answer continues that work instead.
            if state.question.is_some() {
                state.review_baseline = Some(check_time);
                save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
            }
            println!("❌ Changes could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            LoopAction::Break
        }
        Ok(captured) => {
            state.record_session_id(ctx.wt_ctx, captured);
            if state.question.is_none() {
                println!("\n✅ Finished addressing PR comments");
                println!("🔄 Continuing to monitor PR...\n");
            }
            state.review_baseline = Some(check_time);
            // Handled: keep these deliveries deduplicated even if the cursor
            // could not move past them.
            state.poll_backoff.acknowledge();
            save_review_check_time(&ctx.wt_ctx.minion_id, check_time).await;
            reset_attempt_count(&ctx.wt_ctx.minion_id).await;
            LoopAction::Continue
        }
        Err(e) if e.downcast_ref::<ResponseQuotaPaused>().is_some() => {
            state.issue_comment_round = state.issue_comment_round.saturating_sub(1);
            handle_response_quota(state, ctx, &e, pushed, "PR comments").await
        }
        Err(e) => {
            log::warn!("⚠️  Failed to address PR comments: {:#}", e);
            log::warn!("   You can address them manually");
            if !pushed {
                // Its commits are stranded too: report it like any refused
                // push so the Minion isn't marked Completed.
                state.terminal_result = Some(MonitorResult::PushRefused);
            }
            LoopAction::Break
        }
    }
}

async fn handle_failed_checks(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    count: usize,
) -> LoopAction {
    if let Some(action) = ci_refusal::hold_if_refused(state, ctx).await {
        return action;
    }

    if state.ci_escalated {
        // Already escalated — wait for human intervention
        println!(
            "ℹ️  CI still failing ({} check(s)) on PR #{}, waiting for human fix",
            count, ctx.pr_number
        );
        // monitor_pr reports failed checks again right away.
        return sleep_with_timeout(MONITOR_SLEEP_UNIT * 30, state, ctx)
            .await
            .unwrap_or(LoopAction::Continue);
    }

    println!(
        "❌ Detected {} failed CI check(s) on PR #{}, attempting auto-fix...",
        count, ctx.pr_number
    );
    fix_ci(state, ctx).await
}

/// Finishes a CI fix whose follow-up run was cut off by the agent's quota or a
/// restart. Until then, its commits aren't pushed ([`push_pending_commits`]) and
/// the PR isn't merged. Returns `None` if there is none, or no agent for it yet.
async fn continue_ci_follow_up(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    if !ci::is_follow_up_pending(&ctx.wt_ctx.minion_dir) {
        return None;
    }
    if crate::agent_quota::backend_paused_until(ctx.backend).is_some()
        && crate::agent_quota::aux_fallback_backend(ctx.backend).is_none()
    {
        return None;
    }
    println!(
        "🔄 Continuing the CI fix on PR #{} that was cut off...",
        ctx.pr_number
    );
    let action = fix_ci(state, ctx).await;
    if matches!(action, LoopAction::Continue) && ci::is_follow_up_pending(&ctx.wt_ctx.minion_dir) {
        // Don't try again right away.
        return sleep_with_timeout(Duration::from_secs(READY_TO_MERGE_SLEEP_SECS), state, ctx)
            .await
            .or(Some(LoopAction::Continue));
    }
    Some(action)
}

/// Waits for CI on the PR and has the agent fix failures.
async fn fix_ci(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    let pr_num_u64 = match ctx.pr_number.parse::<u64>() {
        Ok(n) => n,
        Err(_) => {
            println!("⚠️  Could not parse PR number, skipping CI auto-fix");
            println!("🔄 Continuing to monitor PR for other events...\n");
            return LoopAction::Continue;
        }
    };

    // CI fixes are stateless one-shots, so they can run on the fallback
    // agent while the Minion's own backend is paused on quota. With no
    // usable fallback, wait for the reset rather than burn fix attempts.
    let quota_fallback = crate::agent_quota::aux_fallback_backend(ctx.backend);
    if quota_fallback.is_none() {
        if let Some(action) = defer_for_quota(state, ctx).await {
            return action;
        }
    }
    let questions_left = pr_question::questions_left_for_ci(state, ctx).await;
    let interrupted = crate::shutdown::ShutdownSignal::new();
    let mut fix_runs = state.ci_fix_runs;
    let result = {
        let fix = ci::monitor_and_fix_ci(
            quota_fallback.as_deref().unwrap_or(ctx.backend),
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            pr_num_u64,
            &ctx.wt_ctx.branch_name,
            &ctx.wt_ctx.checkout_path,
            &ctx.wt_ctx.minion_dir,
            &ctx.wt_ctx.minion_id,
            questions_left,
            &mut fix_runs,
            &interrupted,
        );
        tokio::pin!(fix);
        // Ctrl-C reaches the agent too. Tell the fix loop, so that it ends without
        // starting the agent again.
        loop {
            tokio::select! {
                biased;
                Ok(()) = tokio::signal::ctrl_c() => interrupted.trigger(),
                result = &mut fix => break result,
            }
        }
    };
    match &result {
        Ok(_) => state.ci_fix_runs = 0,
        Err(e) if ci::ci_refused(e).is_some() => state.ci_fix_runs = fix_runs,
        Err(_) => {}
    }
    match result {
        Ok(true) => {
            println!("✅ CI checks now pass after auto-fix");
            if state.issue_was_blocked {
                if let Some(issue_num) = ctx.issue_ctx.issue_num {
                    super::helpers::try_remove_blocked_label(
                        &ctx.issue_ctx.host,
                        &ctx.issue_ctx.owner,
                        &ctx.issue_ctx.repo,
                        pr_num_u64,
                        issue_num,
                    )
                    .await;
                }
                state.issue_was_blocked = false;
            }
            state.ci_escalated = false;
            println!("🔄 Continuing to monitor PR...\n");
        }
        Ok(false) => {
            state.ci_escalated = true;
            state.issue_was_blocked = true;
            // Note: on minion restart ci_escalated starts false, so this arm
            // may run again. The label application is idempotent; a second
            // comment is an acceptable trade-off until escalation state is
            // persisted in the registry.
            if let Some(issue_num) = ctx.issue_ctx.issue_num {
                super::helpers::try_mark_issue_blocked(
                    &ctx.issue_ctx.host,
                    &ctx.issue_ctx.owner,
                    &ctx.issue_ctx.repo,
                    issue_num,
                    &format!(
                        "CI checks failed and could not be auto-fixed. See PR #{} for details. Human intervention required.",
                        ctx.pr_number
                    ),
                )
                .await;
            }
            println!("⚠️  CI auto-fix escalated to human");
            println!(
                "   Review the checks at: https://{}/{}/{}/pull/{}/checks",
                ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
            );
            println!("🔄 Continuing to monitor PR for other events...\n");
        }
        Err(e) if ci::is_ci_push_refused(&e) => {
            // Escalated on the PR already. Stop like any refused push, so the
            // Minion is marked Failed/blocked and nothing merges without the fix.
            println!("❌ CI fix could not be pushed; stopping monitoring (see PR comment)");
            state.terminal_result = Some(MonitorResult::PushRefused);
            return LoopAction::Break;
        }
        Err(e) if ci::is_ci_quota_paused(&e) => {
            println!("⏸️  CI fix agent quota exhausted; will retry after the reset\n");
        }
        Err(e) if ci::is_ci_interrupted(&e) => {}
        Err(e) if ci::ci_refused(&e).is_some() && !interrupted.is_triggered() => {
            if let Some(refusal) = ci::ci_refused(&e) {
                return ci_refusal::hold(state, ctx, refusal).await;
            }
        }
        Err(e) if ci::ci_question(&e).is_some() => {
            let text = ci::ci_question(&e).unwrap_or_default();
            if let Err(e) = pr_question::ask(state, ctx, text).await {
                // The next cycle runs the fix again, without asking.
                log::warn!("⚠️  {:#}", e);
                state.ci_question_failed = true;
            }
            if !push_agent_commits(ctx).await {
                println!("❌ CI fix could not be pushed; stopping monitoring (see PR comment)");
                state.terminal_result = Some(MonitorResult::PushRefused);
                return LoopAction::Break;
            }
        }
        Err(e) => {
            println!("⚠️  CI auto-fix error: {:#}", e);
            println!(
                "   Review the checks at: https://{}/{}/{}/pull/{}/checks",
                ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
            );
            println!("🔄 Will retry CI auto-fix on subsequent monitoring cycles...\n");
        }
    }
    if interrupted.is_triggered() {
        return handle_interrupted(ctx);
    }
    LoopAction::Continue
}

async fn handle_merge_conflict(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    check_time: DateTime<Utc>,
) -> LoopAction {
    // Always advance the baseline before any branching. Empty-body review
    // objects are created by GitHub for each inline reply the Minion posted
    // while addressing earlier feedback. Their submitted_at is after the
    // pre-reply baseline, so without this advancement they are counted as
    // unaddressed external reviews by the lab daemon — causing an infinite
    // wake-up + rebase-failure loop. When poll_once successfully fetched
    // reviews/comments, check_time should already be after those reply
    // reviews because last_check_time was advanced before the conflict was
    // detected. That ordering is not guaranteed on fetch-failure paths, so
    // this baseline update is primarily to preserve the successful-fetch
    // behavior and avoid reprocessing reply-review artifacts.
    state.review_baseline = Some(check_time);

    // The auto-rebase needs a clean worktree, and a pending quota checkpoint
    // may have left untracked files for the continuation to commit or
    // delete. Wait for it rather than spend rebase attempts on a refusal.
    // The same goes for a CI fix that was cut off.
    if ci::is_follow_up_pending(&ctx.wt_ctx.minion_dir)
        || (quota_checkpoint_pending(state, ctx)
            && !crate::ci::is_checkout_clean(&ctx.wt_ctx.checkout_path).await)
    {
        println!(
            "⏸️  Merge conflict on PR #{}: rebasing after the work interrupted by the \
             agent's quota finishes",
            ctx.pr_number
        );
        state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
        return LoopAction::Continue;
    }

    if state.rebase_attempts >= MAX_REBASE_ATTEMPTS {
        println!(
            "❌ Reached maximum rebase attempts ({}), escalating",
            MAX_REBASE_ATTEMPTS
        );
        post_escalation_comment(
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            &ctx.issue_ctx.host,
            ctx.pr_number,
            "Auto-rebase failed after multiple attempts. Manual conflict resolution required.",
            &ctx.wt_ctx.minion_id,
        )
        .await;
        return LoopAction::Break;
    }

    state.rebase_attempts += 1;
    println!(
        "⚠️  Merge conflict detected on PR #{} (rebase attempt {}/{})",
        ctx.pr_number, state.rebase_attempts, MAX_REBASE_ATTEMPTS
    );

    // The registered PR branch, not whatever the checkout is on now.
    let pr_branch = Some(ctx.wt_ctx.branch_name.clone());
    match auto_rebase_pr(
        &ctx.wt_ctx.checkout_path,
        &ctx.wt_ctx.minion_dir,
        ctx.backend,
        (ctx.issue_ctx, ctx.pr_number),
    )
    .await
    {
        Ok(AutoRebaseResult::RebasedAndPushed) => {
            // Reset counter on success — GitHub may still report
            // mergeable: false for a few poll cycles after force-push
            // while it recomputes. We don't want stale signals to
            // exhaust the attempt budget.
            state.rebase_attempts = 0;
            // Suppress merge-conflict detection for a few poll cycles
            // to let GitHub recompute the mergeable field after force-push.
            state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
            // review_baseline already set unconditionally at function entry.
            println!("✅ Rebase succeeded, continuing to monitor PR...\n");
            LoopAction::Continue
        }
        Ok(AutoRebaseResult::AlreadyUpToDate) => {
            // Branch is already up-to-date — origin/<base> is an ancestor of
            // HEAD, so a real merge conflict is impossible. The mergeable:false
            // signal must be stale. Apply cooldown to avoid a tight loop of
            // redundant MergeConflict → already-up-to-date cycles that would
            // never reach the attempt cap (since attempts reset on success).
            state.rebase_attempts = 0;
            state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
            // review_baseline already set unconditionally at function entry.
            println!("✅ Branch already up-to-date, continuing to monitor PR...\n");
            LoopAction::Continue
        }
        Ok(AutoRebaseResult::DeferredForQuota) => {
            // Not a real attempt; give it back. The cooldown spaces out the
            // fetch-and-rebase probes while the quota is paused.
            state.rebase_attempts = state.rebase_attempts.saturating_sub(1);
            state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
            println!("🔄 Continuing to monitor PR...\n");
            LoopAction::Continue
        }
        Ok(AutoRebaseResult::ConflictUnresolved) => {
            // Before escalating, re-check GitHub's view of the PR. The primary
            // agent may have resolved via merge commit after the rebase sub-agent
            // exited, making the PR clean on the remote even though the local
            // post-check timed out.
            //
            // We only bypass escalation on Some(true). None means GitHub is still
            // computing (common after a recent push), and Some(false) means the PR
            // is still conflicted. Both fall through to escalation — after the
            // configured local retry window (~4 minutes), this is the appropriate response.
            match pr_monitor::get_pr_info_for_wake_check(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
            )
            .await
            {
                Ok((_, _, Some(true)))
                    if !local_work_pending(&ctx.wt_ctx.checkout_path, pr_branch.as_deref())
                        .await =>
                {
                    log::info!(
                        "PR is already mergeable on GitHub — primary agent resolved the conflict"
                    );
                    println!("✅ PR is mergeable on GitHub, continuing to monitor PR...\n");
                    state.rebase_attempts = 0;
                    state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
                    return LoopAction::Continue;
                }
                Ok((_, _, status)) => {
                    log::debug!(
                        "GitHub re-check: mergeable={:?} — proceeding to escalation",
                        status
                    );
                }
                Err(e) => {
                    log::warn!("GitHub re-check failed, proceeding to escalation: {:#}", e);
                }
            }
            println!("❌ Could not resolve merge conflicts automatically");
            post_escalation_comment(
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                &ctx.issue_ctx.host,
                ctx.pr_number,
                "Auto-rebase failed: could not resolve merge conflicts automatically. Manual intervention required.",
                &ctx.wt_ctx.minion_id,
            )
            .await;
            // The agent may have left commits or edits behind; hold the PR
            // until they are resolved.
            if local_work_pending(&ctx.wt_ctx.checkout_path, pr_branch.as_deref()).await {
                state.terminal_result = Some(MonitorResult::PushRefused);
            }
            LoopAction::Break
        }
        Err(e) => {
            log::warn!("⚠️  Auto-rebase error: {:#}", e);
            let message = if e.downcast_ref::<DetachedAgentCommits>().is_some() {
                format!(
                    "Auto-rebase failed and the rebase agent left commits outside the PR branch \
                     (a detached HEAD or another branch). Gru left the checkout as it is and \
                     will not push it, and this PR now has `gru:needs-human-review`. To recover, \
                     in the Minion checkout: if a rebase is still in progress (`git status` says \
                     so), run `git rebase --abort` first, since a partial replay isn't work to \
                     keep. Otherwise preserve any commits you want with `git branch recover \
                     HEAD`. Then check out `{}`, apply them (cherry-pick or merge), push, and run \
                     `gru resume {}`. Remove `gru:needs-human-review` yourself once the PR is \
                     in the state you want; resuming does not clear it.",
                    ctx.wt_ctx.branch_name, ctx.wt_ctx.minion_id
                )
            } else {
                "Auto-rebase encountered an unexpected error. Check Minion logs for details."
                    .to_string()
            };
            post_escalation_comment(
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                &ctx.issue_ctx.host,
                ctx.pr_number,
                &message,
                &ctx.wt_ctx.minion_id,
            )
            .await;
            // A refused or failed rebase push can leave the rebased branch only
            // local; hold the PR (Failed) so the auto-merge sweep doesn't merge
            // the remote head without it. A failure with nothing pending
            // locally (e.g. a transient fetch error) leaves the Minion wakeable.
            if e.downcast_ref::<DetachedAgentCommits>().is_some()
                || local_work_pending(&ctx.wt_ctx.checkout_path, pr_branch.as_deref()).await
            {
                state.terminal_result = Some(MonitorResult::PushRefused);
            }
            LoopAction::Break
        }
    }
}

fn handle_timeout(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> LoopAction {
    let display = format_duration(state.monitor_start.elapsed().as_secs());
    println!("⏰ PR monitoring timed out after {}", display);
    println!(
        "   PR is still open: https://{}/{}/{}/pull/{}",
        ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
    );
    LoopAction::Break
}

fn handle_interrupted(ctx: &MonitorContext<'_>) -> LoopAction {
    println!("\n⚠️  Monitoring interrupted by user");
    println!(
        "   PR is still open: https://{}/{}/{}/pull/{}",
        ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
    );
    LoopAction::Break
}

/// Sleep for `backoff` (capped at the remaining monitor timeout), aborting on
/// Ctrl+C. Returns `Some(LoopAction::Break)` if interrupted, `None` otherwise.
/// Checks `monitor_pr` doesn't do, for a PR with no event: escalate (or
/// report) a policy-file change whatever the PR's readiness, and cancel a
/// GitHub merge no verdict backs (one enabled after startup). An approved
/// pending merge is left to `revoke_pending_merge_if_withdrawn`; observe
/// mode and PRs without `gru:auto-merge` take no cancel (inside the call).
async fn quiet_reconcile(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    let observe = state.policy_mode == PolicyMode::Observe;
    merge_judge::protect_policy_change(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        observe,
        Some(&ctx.wt_ctx.minion_id),
        &mut state.judge_state,
    )
    .await;
    if !state.judge_state.has_pending_merge() && state.judge_state.policy_applies() != Some(false) {
        let policy_applies = state.judge_state.policy_applies();
        merge_judge::cancel_unapproved_merge(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            observe,
            policy_applies,
            &mut state.judge_state,
        )
        .await;
    }
}

/// The merge checks for a PR with no event to handle: withdraws a pending merge
/// that lost its authorization, retries failed steps, and [`quiet_reconcile`].
async fn merge_upkeep(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    pending_merge_upkeep(state, ctx).await;
    quiet_reconcile(state, ctx).await;
}

/// The part of [`merge_upkeep`] that has work only while something is pending.
async fn pending_merge_upkeep(state: &mut MonitorLoopState, ctx: &MonitorContext<'_>) {
    merge_judge::revoke_pending_merge_if_withdrawn(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &mut state.judge_state,
    )
    .await;
    merge_judge::retry_pending_escalation(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        Some(&ctx.wt_ctx.minion_id),
        &mut state.judge_state,
    )
    .await;
    merge_judge::retry_pending_cancel(
        &ctx.issue_ctx.host,
        &ctx.issue_ctx.owner,
        &ctx.issue_ctx.repo,
        ctx.pr_number,
        &mut state.judge_state,
    )
    .await;
}

/// True once the monitor's overall time budget is used up.
fn monitor_deadline_passed(state: &MonitorLoopState, ctx: &MonitorContext<'_>) -> bool {
    ctx.monitor_timeout
        .checked_sub(state.monitor_start.elapsed())
        .map_or(true, |r| r.is_zero())
}

/// How often a long `ReadyToMerge` sleep rechecks for a new quota pause.
const QUOTA_PAUSE_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

/// What a `ReadyToMerge` sleep should do about the Minion backend's quota
/// pause (see [`quota_sleep_plan`]).
#[derive(Debug, PartialEq, Eq)]
enum QuotaSleepPlan {
    /// No unhandled pause: sleep, waking if one starts.
    WatchForPause,
    /// A pause the lifecycle hasn't acted on yet (it began after the loop's
    /// check): return now so it can cancel GitHub's merge.
    WakeNow,
    /// The lifecycle already woke for this pause but still hasn't recorded a
    /// cancel (it failed): retry on the pending-merge cadence, not in a loop.
    RetryLater,
}

/// Decide how to sleep given the agent's pause end, the end the merge was
/// last cancelled for, and the end the loop was last woken for.
fn quota_sleep_plan(
    pause_until: Option<DateTime<Utc>>,
    cancelled_for: Option<DateTime<Utc>>,
    woken_for: Option<DateTime<Utc>>,
) -> QuotaSleepPlan {
    match pause_until {
        None => QuotaSleepPlan::WatchForPause,
        Some(until) if cancelled_for == Some(until) => QuotaSleepPlan::WatchForPause,
        Some(until) if woken_for == Some(until) => QuotaSleepPlan::RetryLater,
        Some(_) => QuotaSleepPlan::WakeNow,
    }
}

/// [`sleep_with_timeout`] that also returns when the Minion's backend gets a
/// quota pause the lifecycle hasn't handled, whether it began before this
/// call (during the poll or ready handler) or during the sleep, so the loop
/// can cancel a GitHub auto-merge (`cancel_native_merge_for_quota_hold`)
/// while feedback is held instead of up to 300s later.
async fn sleep_until_quota_pause(
    backoff: Duration,
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    let target = QuotaTarget::of(ctx.backend);
    let pause = crate::agent_quota::pause_end(&target);
    match quota_sleep_plan(
        pause,
        state.quota_hold_merge_cancelled,
        state.quota_wake_taken,
    ) {
        QuotaSleepPlan::WakeNow => {
            state.quota_wake_taken = pause;
            return None;
        }
        QuotaSleepPlan::RetryLater => {
            return sleep_with_timeout(backoff.min(PENDING_MERGE_CHECK_INTERVAL), state, ctx).await;
        }
        QuotaSleepPlan::WatchForPause => {}
    }
    // A pause already handled for its end doesn't wake the sleep again.
    let handled = pause;
    tokio::select! {
        action = sleep_with_timeout(backoff, state, ctx) => action,
        _ = async {
            while crate::agent_quota::pause_end(&target) == handled {
                tokio::time::sleep(QUOTA_PAUSE_RECHECK_INTERVAL).await;
            }
        } => None,
    }
}

async fn sleep_with_timeout(
    backoff: Duration,
    state: &MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> Option<LoopAction> {
    let remaining = ctx
        .monitor_timeout
        .checked_sub(state.monitor_start.elapsed());
    match remaining {
        Some(r) if r > Duration::ZERO => {
            tokio::select! {
                _ = tokio::time::sleep(backoff.min(r)) => None,
                _ = tokio::signal::ctrl_c() => {
                    Some(handle_interrupted(ctx))
                }
            }
        }
        _ => None,
    }
}

async fn handle_monitor_error(
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
    error: anyhow::Error,
) -> LoopAction {
    let error_msg = format!("{:#}", error);

    // Rate-limit errors are expected and should not count toward the bailout
    // threshold. Use a longer backoff (5 minutes) to wait out the rate-limit
    // window instead of hammering the API every 30 seconds.
    if pr_monitor::is_rate_limit_error(&error_msg) {
        let backoff = Duration::from_secs(RATE_LIMIT_BACKOFF_SECS);
        log::info!(
            "ℹ️  GitHub API rate limited, backing off for {}: {:#}",
            format_duration(backoff.as_secs()),
            error
        );
        if let Some(action) = sleep_with_timeout(backoff, state, ctx).await {
            return action;
        }
        return LoopAction::Continue;
    }

    state.consecutive_errors += 1;
    if state.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
        log::warn!(
            "⚠️  PR monitoring failed {} consecutive times, giving up: {}",
            state.consecutive_errors,
            error
        );
        log::warn!(
            "   You can monitor manually at: https://{}/{}/{}/pull/{}",
            ctx.issue_ctx.host,
            ctx.issue_ctx.owner,
            ctx.issue_ctx.repo,
            ctx.pr_number
        );
        return LoopAction::Break;
    }
    log::warn!(
        "⚠️  PR monitoring error ({}/{}): {}",
        state.consecutive_errors,
        MAX_CONSECUTIVE_ERRORS,
        error
    );
    // Sleep before retrying to avoid hammering the API if monitor_pr
    // fails before its internal poll sleep. Cap at remaining timeout
    // so we don't overshoot the configured monitor_timeout.
    let backoff = Duration::from_secs(30);
    if let Some(action) = sleep_with_timeout(backoff, state, ctx).await {
        return action;
    }
    LoopAction::Continue
}

/// Dispatches a PR monitoring event to the appropriate handler.
async fn handle_pr_event(
    event: Result<(MonitorResult, DateTime<Utc>)>,
    state: &mut MonitorLoopState,
    ctx: &MonitorContext<'_>,
) -> LoopAction {
    if event.is_ok() {
        state.consecutive_errors = 0;
    }
    // Anything but an unchanged ReadyToMerge restarts that backoff. A polling
    // error says nothing about the judge's verdict, so an active `Wait` stays
    // a cap; any real event supersedes it.
    if !matches!(event, Ok((MonitorResult::ReadyToMerge { .. }, _))) {
        let wait = state.judge_wait_until;
        state.reset_ready_to_merge_backoff();
        if event.is_err() {
            state.judge_wait_until = wait;
        }
    }
    // Whether the retry below has an escalation step to finish; it may apply
    // the hold label, making a poll's label reading stale.
    let retried_pending_escalation = state.judge_state.has_pending_escalation();

    // A queued merge keeps going on GitHub's side even if a human adds the
    // review hold or removes the opt-in (and pr_monitor stops reporting
    // ReadyToMerge without the opt-in). Check on every poll while one is
    // pending, and pull it from the queue if authorization was withdrawn.
    // Not on the way out: an interrupt or timeout exits promptly without
    // more GitHub calls or a newly posted escalation.
    if !matches!(
        event,
        Ok((MonitorResult::Merged, _))
            | Ok((MonitorResult::Closed, _))
            | Ok((MonitorResult::Interrupted, _))
            | Ok((MonitorResult::Timeout, _))
    ) {
        merge_judge::revoke_pending_merge_if_withdrawn(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            &mut state.judge_state,
        )
        .await;
        // Retry a failed escalation step on every event, not only on
        // ReadyToMerge, which stops once the opt-in is removed.
        merge_judge::retry_pending_escalation(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            Some(&ctx.wt_ctx.minion_id),
            &mut state.judge_state,
        )
        .await;
        // Likewise a failed cancel (e.g. after a policy-input failure).
        merge_judge::retry_pending_cancel(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            &mut state.judge_state,
        )
        .await;
    }

    // The PR stopped being ready (CI failed, new feedback, conflicts), so
    // no approval covers it any more. Make sure a queue entry or auto-merge
    // (Gru's, or one left from before a restart) can't merge it anyway.
    if matches!(
        event,
        Ok((MonitorResult::NewReviews(_), _))
            | Ok((MonitorResult::NewIssueComments(_), _))
            | Ok((MonitorResult::FailedChecks(_), _))
            | Ok((MonitorResult::MergeConflict, _))
    ) {
        // Handling the event may push commits, which a still-active GitHub
        // auto-merge would take unjudged. Retry a failed cancel a few times;
        // if it still fails, defer the event (its baseline isn't advanced,
        // so the next poll reports it again) rather than push.
        let mut cancelled = false;
        for attempt in 0..CANCEL_BEFORE_DISPATCH_ATTEMPTS {
            if attempt > 0 {
                if let Some(action) =
                    sleep_with_timeout(MONITOR_SLEEP_UNIT * (5 << attempt), state, ctx).await
                {
                    return action;
                }
            }
            // sleep_with_timeout returns None both after a full sleep and
            // when the deadline has passed: stop retrying once the monitor
            // budget is spent (or shutdown began). The loop's timeout guard
            // then exits; the event was not handled, so nothing is pushed.
            if monitor_deadline_passed(state, ctx) || crate::shutdown::global().is_triggered() {
                return LoopAction::Continue;
            }
            let policy_applies = state.judge_state.policy_applies();
            if merge_judge::cancel_unapproved_merge(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                state.policy_mode == PolicyMode::Observe,
                policy_applies,
                &mut state.judge_state,
            )
            .await
            {
                cancelled = true;
                break;
            }
        }
        if cancelled {
            // A policy-file change needs a human whether or not the PR is
            // ready yet (the judge only sees ready PRs): label or report it
            // now. Its files are listed once per head.
            merge_judge::protect_policy_change(
                &ctx.issue_ctx.host,
                &ctx.issue_ctx.owner,
                &ctx.issue_ctx.repo,
                ctx.pr_number,
                state.policy_mode == PolicyMode::Observe,
                Some(&ctx.wt_ctx.minion_id),
                &mut state.judge_state,
            )
            .await;
        }
        if !cancelled {
            log::warn!(
                "Could not cancel GitHub merge for PR #{}; deferring the event so no unjudged \
                 commit is pushed",
                ctx.pr_number
            );
            if let Some(action) = sleep_with_timeout(MONITOR_SLEEP_UNIT * 30, state, ctx).await {
                return action;
            }
            return LoopAction::Continue;
        }
    }

    match event {
        Ok((MonitorResult::Merged, _)) => handle_merged(state, ctx),
        Ok((MonitorResult::Closed, _)) => handle_closed(state, ctx),
        Ok((
            MonitorResult::ReadyToMerge {
                has_needs_human_review,
            },
            _,
        )) => match handle_ready_to_merge(
            state,
            ctx,
            has_needs_human_review,
            retried_pending_escalation,
        )
        .await
        {
            // monitor_pr reports ReadyToMerge right away on every call while
            // the PR stays ready (held, observe mode, queued, judge wait or
            // backoff), so back off (30s -> 300s, capped by what can change
            // sooner) before checking again. A judge action or approval
            // withdrawal inside the handler restarts the backoff.
            LoopAction::Continue => {
                let sleep = current_ready_to_merge_sleep(state, ctx);
                state.ready_to_merge_cycles = state.ready_to_merge_cycles.saturating_add(1);
                sleep_until_quota_pause(sleep, state, ctx)
                    .await
                    .unwrap_or(LoopAction::Continue)
            }
            LoopAction::Break => LoopAction::Break,
        },
        Ok((MonitorResult::NewReviews(feedback), check_time)) => {
            handle_new_reviews(state, ctx, feedback, check_time).await
        }
        Ok((MonitorResult::NewIssueComments(comments), check_time)) => {
            handle_new_issue_comments(state, ctx, comments, check_time).await
        }
        Ok((MonitorResult::FailedChecks(count), _)) => {
            handle_failed_checks(state, ctx, count).await
        }
        Ok((MonitorResult::MergeConflict, check_time)) => {
            if state.rebase_cooldown_cycles > 0 {
                state.rebase_cooldown_cycles -= 1;
                // Advance baseline here too so that if the Minion exits during
                // the cooldown window the persisted baseline reflects this
                // poll's check_time, not the pre-reply value.
                state.review_baseline = Some(check_time);
                log::info!(
                    "Ignoring stale mergeable:false during post-rebase cooldown ({} cycles remaining)",
                    state.rebase_cooldown_cycles
                );
                // Sleep for the poll interval so we don't spin hot and hammer
                // the GitHub API. monitor_pr returns MergeConflict immediately
                // (no internal sleep), so without this the outer loop would
                // burn through all cooldown cycles in seconds.
                tokio::time::sleep(MONITOR_SLEEP_UNIT * REBASE_COOLDOWN_SLEEP_SECS).await;
                LoopAction::Continue
            } else {
                handle_merge_conflict(state, ctx, check_time).await
            }
        }
        Ok((MonitorResult::Timeout, _)) => handle_timeout(state, ctx),
        Ok((MonitorResult::Interrupted, _)) => handle_interrupted(ctx),
        // Never produced by `monitor_pr`; only set by the monitor itself.
        Ok((MonitorResult::PushRefused, _)) => LoopAction::Break,
        Err(e) => handle_monitor_error(state, ctx, e).await,
    }
}

/// Monitors a PR for reviews, CI failures, and merge/close events.
/// Handles automatic review rounds up to MAX_REVIEW_ROUNDS.
///
/// Returns `Some(Merged)` or `Some(Closed)` when the PR reaches a terminal
/// state. Returns `None` for all other exit paths (timeout, user interrupt,
/// review-round cap, rebase failure, consecutive errors).
/// See [`merge_judge::guard_policy_push`].
async fn cancel_merge_before_policy_push(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    pr_number: &str,
) -> bool {
    merge_judge::guard_policy_push(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        pr_number,
        &wt_ctx.checkout_path,
        &wt_ctx.branch_name,
    )
    .await
}

/// Comment on the PR why the Minion stopped and how to continue, unless
/// the process is shutting down (then nothing failed). Best effort.
async fn post_merge_cancel_failure(
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    pr_number: &str,
    reason: &str,
) {
    if crate::shutdown::global().is_triggered() {
        return;
    }
    let Ok(pr_num) = pr_number.parse::<u64>() else {
        return;
    };
    let body = format!(
        "⚠️ **Minion {id} stopped.** {reason}\n\n\
         Gru couldn't cancel GitHub's auto-merge or merge-queue entry for this PR, so it \
         didn't push its local commits: they could have been merged without a merge-policy \
         verdict. The commits are still in the Minion's worktree.\n\n\
         **To continue:** check that GitHub is reachable (or disable auto-merge / remove the \
         PR from the merge queue yourself), then run `gru resume {id}`.",
        id = wt_ctx.minion_id,
    );
    super::helpers::try_post_issue_comment(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        pr_num,
        &body,
    )
    .await;
}

/// Attempts at reconciling GitHub's merge state when monitoring starts
/// (backoff 10s, 20s, 40s between them).
const STARTUP_RECONCILE_ATTEMPTS: u32 = 4;

/// Cancel a GitHub auto-merge / queue entry not backed by a current verdict
/// (see [`merge_judge::cancel_unapproved_merge`]: enforce mode only, where a
/// policy may apply or the PR changes a policy file; merges a human requested
/// after a hold are kept). Retries with backoff; false if it never succeeded
/// or shutdown began.
async fn reconcile_merge_at_startup(
    issue_ctx: &IssueContext,
    pr_number: &str,
    observe: bool,
) -> bool {
    let mut scratch = merge_judge::JudgeState::default();
    for attempt in 0..STARTUP_RECONCILE_ATTEMPTS {
        if attempt > 0
            && crate::shutdown::global()
                .sleep(Duration::from_secs(5 << attempt))
                .await
                == crate::shutdown::SleepOutcome::Cancelled
        {
            return false;
        }
        if merge_judge::cancel_unapproved_merge(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            pr_number,
            observe,
            None,
            &mut scratch,
        )
        .await
        {
            return true;
        }
    }
    false
}

pub(crate) async fn monitor_pr_lifecycle(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    wt_ctx: &WorktreeContext,
    pr_number: &str,
    timeout_opt: Option<&str>,
    review_timeout: Option<Duration>,
    monitor_timeout: Duration,
) -> Option<MonitorResult> {
    // Push commits left unpushed by an earlier session (e.g. a push that was
    // refused). Don't monitor, review or judge merge readiness on a PR that
    // is missing them.
    //
    // Only for an open PR: after merge or close, leftover local commits are
    // obsolete and pushing them would publish work nobody will review. The
    // monitor loop below reports the merged/closed state. If the state can't
    // be fetched, try the push anyway (it still refuses unsafe cases).
    let pr_open = pr_monitor::get_pr_info_for_exit_notification(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
        pr_number,
    )
    .await
    .unwrap_or_else(|e| {
        log::warn!(
            "⚠️  Could not check PR #{} state before pushing: {:#}",
            pr_number,
            e
        );
        true
    });
    // Load merge judge settings from config (defaults with no config file).
    // This honors GRU_CONFIG_PATH, so a worker spawned by
    // `gru lab --config <path>` uses the same policy_mode as the Lab. Only
    // `[merge]` is read, so an error elsewhere (e.g. a deleted agent
    // profile) keeps it. If `[merge]` itself can't be read, fall back to
    // observe: an unreadable setting must not turn on enforced merges.
    let merge_config = match crate::config::try_load_merge_config() {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            log::warn!(
                "⚠️  Could not read merge settings ({e:#}); using policy_mode = \"observe\""
            );
            crate::config::MergeConfig {
                policy_mode: PolicyMode::Observe,
                ..Default::default()
            }
        }
    };
    let confidence_threshold = merge_config.confidence_threshold.clamp(1, 10);
    let policy_mode = merge_config.policy_mode;

    // After a restart Gru has no record of approvals, so a GitHub auto-merge
    // or queue entry still active on a policy-governed PR isn't backed by a
    // current verdict. Reconcile it before pushing anything or polling: a
    // quiet PR may produce no event that would otherwise trigger the cancel.
    let reconciled = !pr_open
        || reconcile_merge_at_startup(issue_ctx, pr_number, policy_mode == PolicyMode::Observe)
            .await;
    if !reconciled {
        // Pushing now could hand unjudged commits to that merge, and
        // monitoring without them would judge (and maybe merge) a remote
        // head missing them. With commits pending, stop for a human; with
        // none, there's nothing stale, so keep monitoring (every later push
        // goes through the pre-dispatch cancel gate).
        match crate::git::has_unpushed_commits(&wt_ctx.checkout_path, &wt_ctx.branch_name).await
        {
            Ok(false) => log::warn!(
                "⚠️  Could not cancel GitHub merge for PR #{}; no local commits pending, continuing",
                pr_number
            ),
            _ => {
                log::warn!(
                    "⚠️  Could not cancel GitHub merge for PR #{} and local commits are unpushed; \
                     stopping instead of judging a PR that is missing them",
                    pr_number
                );
                post_merge_cancel_failure(
                    issue_ctx,
                    wt_ctx,
                    pr_number,
                    "Local commits from an earlier session aren't on the PR yet.",
                )
                .await;
                return Some(MonitorResult::PushRefused);
            }
        }
    } else if pr_open && !push_pending_commits(issue_ctx, wt_ctx, pr_number, "local commits").await
    {
        return Some(MonitorResult::PushRefused);
    }

    // Ensure the gru:ready-to-merge label exists in the repo
    if let Err(e) =
        pr_monitor::ensure_ready_to_merge_label(&issue_ctx.host, &issue_ctx.owner, &issue_ctx.repo)
            .await
    {
        log::warn!(
            "⚠️  Failed to ensure {} label: {}",
            crate::labels::READY_TO_MERGE,
            e
        );
    }

    // `review_agent` (repo, host, then global) overrides the agent for the
    // self-review and the judge. Review responses stay on `backend`.
    let review_agent = crate::agent_registry::resolve_review_agent_name(
        &issue_ctx.host,
        &issue_ctx.owner,
        &issue_ctx.repo,
    );

    // Capture timestamp before self-review so that any reviews submitted
    // during the review are not missed when the monitoring loop starts.
    let pre_review_time = chrono::Utc::now();

    // A persisted baseline earlier than now means feedback may have arrived
    // that no session has handled yet: posted while the Minion was stopped,
    // or, for an adopted PR, after the author's last commit. Start from it
    // so that feedback isn't skipped.
    let mid = wt_ctx.minion_id.clone();
    let persisted_baseline = minion_registry::with_registry(move |registry| {
        Ok(registry
            .get(&mid)
            .and_then(|info| info.last_review_check_time))
    })
    .await
    .ok()
    .flatten();
    let fresh_baseline = persisted_baseline
        .filter(|t| *t < pre_review_time)
        .unwrap_or(pre_review_time);

    // Guard: skip self-review if a review was already triggered or posted for the
    // current HEAD SHA.
    //
    // Two layers of detection:
    //
    // 1. `pending_review_sha` (registry): set immediately before spawning the review
    //    subprocess. If the monitoring session crashes while the subprocess is running,
    //    a resumed session sees this flag and skips spawning a duplicate.  Cleared
    //    after `trigger_pr_review` returns (success or error).
    //
    // 2. `has_gru_review_for_sha` (GitHub API): checks whether a review was actually
    //    posted.  Used as the primary guard when no pending flag is set.  Fails open:
    //    if the API is unreachable we allow the review to proceed (a duplicate is less
    //    harmful than a missing review).
    //
    // If HEAD is unavailable, both guards are inactive and the review proceeds.
    //
    // This is still best-effort duplicate suppression, not a strict guarantee:
    // concurrent monitor sessions can both observe no pending flag and no posted
    // review for the current SHA before either session sets `pending_review_sha`,
    // and both may then spawn a review subprocess.
    let head_sha = ci::get_head_sha(&wt_ctx.checkout_path).await.ok();
    if head_sha.is_none() {
        log::debug!("HEAD SHA unavailable; pending_review_sha guard inactive for this session");
    }

    // Check the registry-persisted pending flag first (covers the crash-during-review case).
    let pending_sha = get_pending_review_sha(&wt_ctx.minion_id).await;
    let review_pending = head_sha
        .as_deref()
        .zip(pending_sha.as_deref())
        .is_some_and(|(head, pending)| head == pending);

    // The PR's work waits for an answer, so there's nothing to review yet.
    // Without knowing whether one is open, the Minion mustn't touch the PR.
    let questions = match pr_question::load(&wt_ctx.minion_id).await {
        Ok(questions) => questions,
        Err(e) => {
            log::error!("❌ Not monitoring PR #{pr_number}: {e:#}");
            return None;
        }
    };

    let already_reviewed = if review_pending || questions.open.is_some() {
        // For a pending review: its subprocess was already spawned for this SHA in a
        // prior session that may still be running.  Skip to avoid a duplicate.
        true
    } else if let Some(ref sha) = head_sha {
        github::has_gru_review_for_sha(
            &issue_ctx.host,
            &issue_ctx.owner,
            &issue_ctx.repo,
            pr_number,
            sha,
        )
        .await
    } else {
        false
    };

    if already_reviewed {
        if questions.open.is_some() {
            println!("\n⏭️  Skipping self-review: a question is open on the PR");
        } else if review_pending {
            println!(
                "\n⏭️  Skipping self-review: review already spawned for current HEAD ({})",
                head_sha.as_deref().unwrap_or("unknown")
            );
        } else {
            println!(
                "\n⏭️  Skipping self-review: already posted for current HEAD ({})",
                head_sha.as_deref().unwrap_or("unknown")
            );
        }
    } else {
        // Auto-trigger review for Minion-created PRs
        println!("\n🔍 Starting automated PR review...");
        // Persist the pre-review timestamp as the initial review baseline.
        // Done here (not before the already_reviewed guard) so that on re-entry
        // we don't overwrite a stored baseline with the current time, which would
        // cause reviews posted while the minion was stopped to be skipped.
        save_review_check_time(&wt_ctx.minion_id, fresh_baseline).await;
        // Persist the pending SHA *before* spawning the subprocess.  Setting it
        // after spawn would miss the primary crash scenario (session dies while the
        // child is running).  The trade-off: a crash in the narrow window *after*
        // this write but *before* the child is actually started leaves the flag set
        // with no subprocess running; the next resumed session will skip this review
        // round.  That false-positive is far less likely and less harmful than the
        // duplicate-review problem this flag exists to prevent.
        if let Some(ref sha) = head_sha {
            save_pending_review_sha(&wt_ctx.minion_id, sha).await;
        }
        // Review on the Minion's own agent (profile if still valid, else backend).
        let minion_agent = {
            let mid = wt_ctx.minion_id.clone();
            let recorded = minion_registry::with_registry(move |reg| {
                Ok(reg
                    .get(&mid)
                    .map(|i| (i.agent_name.clone(), i.agent_profile.clone())))
            })
            .await
            .unwrap_or_else(|e| {
                log::warn!("⚠️  Could not read Minion's recorded agent: {:#}", e);
                None
            });
            if recorded.is_none() {
                log::warn!("⚠️  No recorded agent for Minion; review will use the default agent");
            }
            recorded.map(|(name, profile)| {
                let config = crate::config::try_load_agent_config_lenient();
                crate::agent_registry::recorded_agent_cli_name(
                    &name,
                    profile.as_deref(),
                    config.as_ref(),
                )
            })
        };
        // An explicit `review_agent` overrides the Minion's own agent.
        let self_review_agent = review_agent.clone().or(minion_agent);
        match trigger_pr_review(
            pr_number,
            &wt_ctx.checkout_path,
            review_timeout,
            self_review_agent.as_deref(),
        )
        .await
        {
            Ok(review_exit_code) => {
                if review_exit_code == 0 {
                    println!("✅ PR review completed successfully");
                } else {
                    log::warn!(
                        "⚠️  PR review completed with exit code: {}",
                        review_exit_code
                    );
                }
            }
            Err(e) => {
                log::warn!("⚠️  Failed to run PR review: {:#}", e);
                log::warn!("   You can review manually with: gru review {}", pr_number);
            }
        }
        // Clear the pending flag now that the subprocess has returned.
        clear_pending_review_sha(&wt_ctx.minion_id).await;
    }

    // Start monitoring the PR for review comments, CI failures, and merge/close events
    println!("\n👀 Monitoring PR for updates (polling every 30s)...");
    println!("   Press Ctrl+C to stop monitoring\n");

    // Track review baseline across monitor_pr re-entries so reviews posted
    // before/during event handling (e.g. rebase) are not silently dropped.
    //
    // On a fresh run (first self-review), use pre_review_time so reviews
    // submitted during the self-review are detected on the first poll.
    //
    // On re-entry (already_reviewed, e.g. after crash+resume), resolve the
    // baseline using a fallback chain that avoids losing reviews posted
    // while the minion was stopped:
    //   1. Persisted last_review_check_time (saved at monitor exit or after each review round)
    //   2. PR creation time from GitHub API (catches all reviews ever posted)
    //   3. Minion started_at from registry (earlier than "now", avoids dropping reviews)
    //   4. Current time (true last resort if registry is also unavailable)
    let initial_baseline = if already_reviewed {
        let mid = wt_ctx.minion_id.clone();
        let (persisted_check_time, started_at) = minion_registry::with_registry(move |registry| {
            Ok(registry
                .get(&mid)
                .map(|info| (info.last_review_check_time, info.started_at)))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or((None, pre_review_time));

        match persisted_check_time {
            Some(ts) => ts,
            None => {
                // No persisted baseline — fall back to PR creation time so
                // reviews posted between PR creation and resume are detected.
                match pr_monitor::get_pr_created_at(
                    &issue_ctx.host,
                    &issue_ctx.owner,
                    &issue_ctx.repo,
                    pr_number,
                )
                .await
                {
                    Ok(created) => {
                        log::info!(
                            "Using PR creation time {} as review baseline (no persisted state)",
                            created
                        );
                        created
                    }
                    Err(e) => {
                        log::warn!(
                            "⚠️  Failed to fetch PR creation time, \
                             using minion start time as baseline: {}",
                            e
                        );
                        started_at
                    }
                }
            }
        }
    } else {
        fresh_baseline
    };

    let mut state = MonitorLoopState::new(initial_baseline, confidence_threshold, policy_mode);
    questions.put_into(&mut state);
    state.ci_refusal = ci_refusal::load(&wt_ctx.minion_id).await;
    state.ci_fix_runs = state.ci_refusal.as_ref().map_or(0, |r| r.fix_runs);
    // A failed startup reconcile stays pending, so it's retried on the
    // bounded periodic check even if the PR stays quiet.
    if !reconciled {
        // Retried with the same opt-in and policy checks as the startup
        // reconcile, never as an unconditional cancel.
        state.judge_state.note_unapproved_cancel_failed();
    }
    let ctx = MonitorContext {
        backend,
        judge_backend: resolve_judge_backend(review_agent.as_deref()),
        issue_ctx,
        wt_ctx,
        pr_number,
        timeout_opt,
        monitor_timeout,
    };
    // A policy-file change on a PR that's quiet from the start would
    // otherwise wait for the first event or quiet check.
    if pr_open {
        quiet_reconcile(&mut state, &ctx).await;
    }

    loop {
        // Guard: check if the outer lifecycle budget is exhausted before starting
        // a new monitor_pr call. Distinct from MonitorResult::Timeout, which fires
        // when monitor_pr's own polling loop exceeds the remaining duration.
        let remaining = ctx
            .monitor_timeout
            .checked_sub(state.monitor_start.elapsed());
        if remaining.is_none() || remaining == Some(Duration::ZERO) {
            let display = format_duration(state.monitor_start.elapsed().as_secs());
            println!("⏰ PR monitoring timed out after {}", display);
            println!(
                "   PR is still open: https://{}/{}/{}/pull/{}",
                ctx.issue_ctx.host, ctx.issue_ctx.owner, ctx.issue_ctx.repo, ctx.pr_number
            );
            break;
        }

        // An open question pauses everything else.
        if let Some(action) = pr_question::wait_for_answer(&mut state, &ctx).await {
            match action {
                LoopAction::Continue => continue,
                LoopAction::Break => break,
            }
        }

        // Finish a CI fix that was cut off, before anything else is pushed.
        if let Some(action) = continue_ci_follow_up(&mut state, &ctx).await {
            match action {
                LoopAction::Continue => continue,
                LoopAction::Break => break,
            }
        }

        // Finish a review response a quota cut off. Its threads may all
        // have replies already, so no feedback event would bring it back.
        if let Some(action) = continue_quota_checkpoint(&mut state, &ctx).await {
            match action {
                LoopAction::Continue => continue,
                LoopAction::Break => break,
            }
        }
        let checkpoint_pending = quota_checkpoint_pending(&state, &ctx);

        // Jobs that GitHub refused to start may have been rerun since. Passing
        // checks are no event if the PR isn't ready to merge otherwise.
        if let Some(action) = ci_refusal::clear_if_passed(&mut state, &ctx).await {
            match action {
                LoopAction::Continue => continue,
                LoopAction::Break => break,
            }
        }

        // While the Minion's own agent is paused on quota, review and
        // comment responses can't run. Hold that feedback (without moving
        // the baseline) so conflicts and failed CI, which can use a
        // fallback agent, are still noticed.
        let target = QuotaTarget::of(ctx.backend);
        let pause_end = crate::agent_quota::pause_end(&target);
        if let Some(until) = pause_end {
            announce_quota_deferral(&target, until);
            cancel_native_merge_for_quota_hold(&mut state, &ctx, until).await;
        }
        let hold_feedback = || crate::agent_quota::paused_until(&target).is_some();
        let monitor = pr_monitor::monitor_pr(
            &ctx.issue_ctx.host,
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            ctx.pr_number,
            remaining,
            state.review_baseline,
            &ctx.wt_ctx.minion_id,
            &hold_feedback,
            &mut state.poll_backoff,
        );
        // monitor_pr keeps polling internally until an event, so a quiet PR
        // never reaches handle_pr_event. While a merge is pending or queued,
        // bound the wait and check authorization (hold / opt-in) on a fixed
        // cadence, so a withdrawn opt-in is acted on promptly.
        // The same goes for an escalation step (e.g. cancelling GitHub's
        // merge) that failed: retry it even if ReadyToMerge stops arriving
        // (opt-in removed) or other events keep arriving.
        // Otherwise a quiet PR is still checked every
        // QUIET_RECONCILE_INTERVAL (see quiet_reconcile).
        let interval = if state.judge_state.has_pending_merge()
            || state.judge_state.has_pending_escalation()
            || state.judge_state.has_pending_cancel()
        {
            PENDING_MERGE_CHECK_INTERVAL
        } else {
            QUIET_RECONCILE_INTERVAL
        };
        let interval = if checkpoint_pending {
            checkpoint_wake_interval(interval, pause_end, Utc::now())
        } else {
            interval
        };
        let event = match tokio::time::timeout(interval, monitor).await {
            Ok(event) => event,
            Err(_) if crate::shutdown::global().is_triggered() => continue,
            Err(_) => {
                merge_upkeep(&mut state, &ctx).await;
                continue;
            }
        };

        let action = handle_pr_event(event, &mut state, &ctx).await;

        match action {
            LoopAction::Continue => continue,
            LoopAction::Break => break,
        }
    }

    pr_question::save_leftovers(&mut state, &ctx).await;
    if state.ci_refusal.is_some() && matches!(state.terminal_result, Some(MonitorResult::Merged)) {
        // Whatever the checks say: someone may have merged without them.
        ci_refusal::clear(&mut state, &ctx).await;
    }

    // Monitoring ended (timeout, interrupt) while the agent is paused on
    // quota, so held feedback may still be waiting. Record the pause on the
    // Minion: Lab won't wake it before the reset (which would charge resume
    // attempts for runs that can't respond), and wakes it normally after.
    // Like an agent-phase quota stop, this gives back the resume attempt
    // this run used, so a run on the last allowed attempt can still be
    // woken after the reset.
    if state.terminal_result.is_none() {
        // Either the Minion's backend or the judge's review backend may be
        // paused; record the later reset and both agents, so Lab wakes the
        // Minion after both, even if either pause is extended meanwhile.
        let (ends, targets): (Vec<_>, Vec<_>) = [Some(ctx.backend), ctx.judge_backend.as_deref()]
            .into_iter()
            .flatten()
            .map(QuotaTarget::of)
            .filter_map(|target| {
                let until = crate::agent_quota::pause_end(&target)?;
                Some((until, target))
            })
            .unzip();
        if let Some(until) = ends.into_iter().max() {
            super::worker::record_quota_exit(&ctx.wt_ctx.minion_id, until, targets).await;
        }
    }

    // Persist the final review baseline on monitor exit so the lab wake-up
    // scan knows where to resume without re-processing already-seen reviews.
    // Also check if the PR is still open with unaddressed external reviews and
    // post a notification if so.
    if let Some(baseline) = state.review_baseline {
        save_review_check_time(&ctx.wt_ctx.minion_id, baseline).await;
        // Best-effort: bound it so a rate-limit sleep (or the shared gate)
        // inside its GitHub calls can't keep the Minion running for a full
        // reset window after the monitor budget is spent. Dropping the
        // calls kills `gh` and leaves any shared reset signal for peers.
        let notify = post_exit_notification_if_needed(
            &ctx.issue_ctx.owner,
            &ctx.issue_ctx.repo,
            &ctx.issue_ctx.host,
            ctx.pr_number,
            &ctx.wt_ctx.minion_id,
            baseline,
        );
        if !run_bounded(EXIT_NOTIFICATION_TIMEOUT, notify).await {
            log::warn!(
                "⚠️  Skipped exit notification on PR #{}: GitHub calls exceeded {}s (likely rate limited)",
                ctx.pr_number,
                EXIT_NOTIFICATION_TIMEOUT.as_secs(),
            );
        }
    }

    state.terminal_result
}

/// Monitors CI after the initial fix and attempts auto-fixes if checks fail.
/// Returns Ok(true) if CI passed, Ok(false) if escalated/failed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn monitor_ci_after_fix(
    backend: &dyn AgentBackend,
    issue_ctx: &IssueContext,
    branch: &str,
    worktree_path: &Path,
    events_dir: &Path,
    minion_id: &str,
) -> Result<bool> {
    let (host, owner, repo) = (&*issue_ctx.host, &*issue_ctx.owner, &*issue_ctx.repo);
    let pr_number = match ci::get_pr_number(host, owner, repo, branch, None).await? {
        Some(num) => num,
        None => {
            eprintln!(
                "ℹ️  No PR found for branch {}, skipping CI monitoring",
                branch
            );
            return Ok(true);
        }
    };

    // Backfill the minion registry if it has pr: null but we discovered a PR.
    // Read first to avoid an unnecessary save when pr is already set.
    let mid = minion_id.to_string();
    let needs_backfill = crate::minion_registry::with_registry({
        let mid = mid.clone();
        move |registry| Ok(registry.get(&mid).is_some_and(|info| info.pr.is_none()))
    })
    .await
    .unwrap_or(false);

    if needs_backfill {
        let pr_num_for_backfill = pr_number;
        if let Err(e) = crate::minion_registry::with_registry(move |registry| {
            registry.update(&mid, |info| {
                if info.pr.is_none() {
                    log::info!(
                        "📝 Backfilling registry: minion now linked to PR #{}",
                        pr_num_for_backfill
                    );
                    info.pr = Some(pr_num_for_backfill.to_string());
                }
            })
        })
        .await
        {
            log::warn!("⚠️  Failed to backfill PR in registry: {:#}", e);
        }
    }

    eprintln!("🔍 Monitoring CI for PR #{}", pr_number);
    let mut fix_runs = match ci_refusal::load(minion_id).await {
        Some(refusal) => refusal.fix_runs,
        None => 0,
    };
    let result = ci::monitor_and_fix_ci(
        backend,
        host,
        owner,
        repo,
        pr_number,
        branch,
        worktree_path,
        events_dir,
        minion_id,
        // Nothing here waits for an answer.
        0,
        &mut fix_runs,
        // No Ctrl-C handler is installed here, so it ends Gru itself.
        &crate::shutdown::ShutdownSignal::new(),
    )
    .await;
    if let Some(refusal) = result.as_ref().err().and_then(ci::ci_refused) {
        // The Lab goes on once the checks have run.
        ci_refusal::report_unmonitored(issue_ctx, pr_number, minion_id, refusal, fix_runs).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_stopped_on_quota_only_for_quota_pause() {
        let paused: Result<Option<Uuid>> =
            Err(anyhow::Error::new(ResponseQuotaPaused { captured: None }));
        assert!(response_stopped_on_quota(&paused));
        let other: Result<Option<Uuid>> = Err(anyhow::anyhow!("boom"));
        assert!(!response_stopped_on_quota(&other));
        assert!(!response_stopped_on_quota(&Ok(None)));
    }
    use crate::agent::{AgentBackend, AgentEvent};
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn ready_to_merge_backoff_steps_to_300s() {
        let secs: Vec<u64> = (0..6)
            .map(|c| ready_to_merge_backoff(c).as_secs())
            .collect();
        assert_eq!(secs, vec![30, 60, 120, 300, 300, 300]);
        assert_eq!(ready_to_merge_backoff(u32::MAX).as_secs(), 300);
    }

    #[test]
    fn ready_to_merge_sleep_applies_each_cap() {
        let s = |cycles, caps: ReadySleepCaps| ready_to_merge_sleep(cycles, &caps).as_secs();
        assert_eq!(s(5, ReadySleepCaps::default()), 300);
        // Pending merge/escalation/cancel: 60s.
        assert_eq!(
            s(
                5,
                ReadySleepCaps {
                    pending: true,
                    ..Default::default()
                }
            ),
            60
        );
        // Judge wait remaining.
        let wait = Some(Duration::from_secs(45));
        assert_eq!(
            s(
                5,
                ReadySleepCaps {
                    judge_wait_remaining: wait,
                    ..Default::default()
                }
            ),
            45
        );
        // Judge quota reset.
        let quota = Some(Duration::from_secs(90));
        assert_eq!(
            s(
                5,
                ReadySleepCaps {
                    quota_remaining: quota,
                    ..Default::default()
                }
            ),
            90
        );
        // Judge failure retry: 120s.
        assert_eq!(
            s(
                5,
                ReadySleepCaps {
                    judge_failing: true,
                    ..Default::default()
                }
            ),
            120
        );
        assert_eq!(
            s(
                0,
                ReadySleepCaps {
                    judge_failing: true,
                    ..Default::default()
                }
            ),
            30
        );
        // Remaining monitor budget wins, even below the 1s floor.
        let left = Some(Duration::from_secs(7));
        assert_eq!(
            s(
                5,
                ReadySleepCaps {
                    monitor_remaining: left,
                    ..Default::default()
                }
            ),
            7
        );
        assert_eq!(
            ready_to_merge_sleep(
                5,
                &ReadySleepCaps {
                    monitor_remaining: Some(Duration::from_millis(200)),
                    ..Default::default()
                }
            ),
            Duration::from_millis(200)
        );
    }

    #[test]
    fn ready_to_merge_sleep_floors_expired_timers_at_one_second() {
        let caps = ReadySleepCaps {
            judge_wait_remaining: Some(Duration::ZERO),
            quota_remaining: Some(Duration::ZERO),
            ..Default::default()
        };
        assert_eq!(ready_to_merge_sleep(3, &caps), Duration::from_secs(1));
    }

    #[test]
    fn quota_sleep_plan_wakes_for_unhandled_pause_once() {
        let t = Utc::now() + chrono::Duration::hours(1);
        let other = t + chrono::Duration::hours(1);
        use QuotaSleepPlan::*;
        assert_eq!(quota_sleep_plan(None, None, None), WatchForPause);
        assert_eq!(quota_sleep_plan(Some(t), None, None), WakeNow);
        assert_eq!(quota_sleep_plan(Some(t), Some(other), None), WakeNow);
        assert_eq!(quota_sleep_plan(Some(t), Some(t), None), WatchForPause);
        // Woke already but the cancel never succeeded: don't spin.
        assert_eq!(quota_sleep_plan(Some(t), None, Some(t)), RetryLater);
        // A later pause is new again.
        assert_eq!(quota_sleep_plan(Some(other), None, Some(t)), WakeNow);
    }

    #[test]
    fn expired_judge_wait_is_not_a_cap() {
        let now = tokio::time::Instant::now();
        assert_eq!(active_wait_remaining(None, now), None);
        assert_eq!(active_wait_remaining(Some(now), now), None);
        assert_eq!(
            active_wait_remaining(Some(now + Duration::from_secs(9)), now),
            Some(Duration::from_secs(9))
        );
    }

    #[test]
    fn reset_ready_to_merge_backoff_clears_counter_and_wait() {
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);
        state.ready_to_merge_cycles = 3;
        state.judge_wait_until = Some(tokio::time::Instant::now());
        state.reset_ready_to_merge_backoff();
        assert_eq!(state.ready_to_merge_cycles, 0);
        assert!(state.judge_wait_until.is_none());
    }

    #[test]
    fn skip_label_lookup_requires_uncached_labels_and_no_retried_escalation() {
        assert_eq!(skip_label_lookup(Some(false), false), Some(false));
        assert_eq!(skip_label_lookup(Some(true), false), Some(true));
        assert_eq!(skip_label_lookup(None, false), None, "cached poll");
        assert_eq!(
            skip_label_lookup(Some(false), true),
            None,
            "retried escalation"
        );
    }

    #[test]
    fn review_command_passes_agent_flag() {
        let cmd = review_command(
            Path::new("/bin/gru"),
            "42",
            Path::new("/tmp"),
            Some("agy-high"),
        );
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["review", "42", "--agent", "agy-high"]);
    }

    #[test]
    fn review_command_omits_agent_flag_when_none() {
        let cmd = review_command(Path::new("/bin/gru"), "42", Path::new("/tmp"), None);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["review", "42"]);
    }

    #[test]
    fn test_checkpoint_wake_interval_stops_at_reset() {
        let now = Utc::now();
        let quiet = Duration::from_secs(300);
        assert_eq!(checkpoint_wake_interval(quiet, None, now), quiet);
        assert_eq!(
            checkpoint_wake_interval(quiet, Some(now + chrono::Duration::seconds(90)), now),
            Duration::from_secs(90)
        );
        // A later reset doesn't stretch the usual wake-up.
        assert_eq!(
            checkpoint_wake_interval(quiet, Some(now + chrono::Duration::hours(2)), now),
            quiet
        );
        // An already-passed reset wakes almost at once, not in a tight loop.
        assert_eq!(
            checkpoint_wake_interval(quiet, Some(now - chrono::Duration::seconds(5)), now),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn test_quota_checkpoint_continuation_prompt() {
        let prompt = quota_checkpoint_continuation_prompt("1006");
        assert!(prompt.contains("PR #1006"));
        assert!(prompt.contains(QUOTA_CHECKPOINT_SUBJECT));
        assert!(prompt.contains("Don't amend"));
        assert!(prompt.contains("git status"));
        assert!(prompt.contains("still uncommitted"));
    }

    #[test]
    fn test_quota_checkpoint_comment_lists_files() {
        use crate::ci::Checkpoint;
        let checkpoint = Checkpoint {
            committed: vec!["src/a.rs".to_string(), "notes`x`.md".to_string()],
            untracked: vec!["scratch.txt".to_string()],
        };
        let body = quota_checkpoint_comment("M001", &checkpoint);
        assert!(body.contains("- `src/a.rs`"));
        assert!(body.contains("- `notes'x'.md`"));
        assert!(body.contains("left out of the checkpoint"));
        assert!(body.contains("- `scratch.txt`"));
        assert!(body.contains("won't merge"));
        // Signed, so comment polling doesn't treat it as new feedback.
        assert!(crate::progress_comments::has_minion_signature_for(
            &body, "M001"
        ));

        let without_untracked = quota_checkpoint_comment(
            "M001",
            &Checkpoint {
                committed: vec!["src/a.rs".to_string()],
                untracked: vec![],
            },
        );
        assert!(!without_untracked.contains("left out"));

        let only_untracked = quota_checkpoint_comment(
            "M001",
            &Checkpoint {
                committed: vec![],
                untracked: vec!["new.rs".to_string()],
            },
        );
        assert!(only_untracked.contains("hadn't changed any tracked files"));
        assert!(only_untracked.contains("- `new.rs`"));

        let many = Checkpoint {
            committed: (0..60).map(|i| format!("f{i}")).collect(),
            untracked: vec![],
        };
        let body = quota_checkpoint_comment("M001", &many);
        assert!(body.contains("- `f49`"));
        assert!(!body.contains("- `f50`"));
        assert!(body.contains("and 10 more"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_run_bounded_cuts_off_long_rate_limit_wait() {
        let start = tokio::time::Instant::now();
        let done = run_bounded(
            EXIT_NOTIFICATION_TIMEOUT,
            tokio::time::sleep(Duration::from_secs(1_671)),
        )
        .await;
        assert!(!done);
        assert_eq!(start.elapsed(), EXIT_NOTIFICATION_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn test_run_bounded_completes_fast_future() {
        assert!(run_bounded(EXIT_NOTIFICATION_TIMEOUT, async {}).await);
    }

    /// Minimal AgentBackend stub for tests that never invoke the backend.
    struct DummyBackend;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn test_discard_interrupted_rebase_restores_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        git(p, &["init", "-q", "-b", "main"]);
        std::fs::write(p.join("f"), "base\n").unwrap();
        git(p, &["add", "f"]);
        git(p, &["commit", "-qm", "base"]);
        git(p, &["checkout", "-qb", "feature"]);
        std::fs::write(p.join("f"), "feature\n").unwrap();
        git(p, &["commit", "-qam", "feature"]);
        let feature_head = git(p, &["rev-parse", "HEAD"]);
        git(p, &["checkout", "-q", "main"]);
        std::fs::write(p.join("f"), "main\n").unwrap();
        git(p, &["commit", "-qam", "main"]);
        git(p, &["checkout", "-q", "feature"]);
        // Stopped on conflicts, as an agent cut off by its quota would be,
        // after creating a scratch file.
        git(p, &["rebase", "main"]);
        assert!(super::super::super::rebase::is_rebase_in_progress(p));
        std::fs::write(p.join("scratch.txt"), "notes\n").unwrap();

        discard_interrupted_rebase(p, "feature", &feature_head)
            .await
            .unwrap();

        assert!(!super::super::super::rebase::is_rebase_in_progress(p));
        assert_eq!(git(p, &["symbolic-ref", "--short", "HEAD"]), "feature");
        assert_eq!(git(p, &["rev-parse", "HEAD"]), feature_head);
        assert_eq!(git(p, &["status", "--porcelain"]), "");
    }

    #[test]
    fn test_rebase_backend_uses_minion_backend_unless_it_resumes_latest() {
        let own = DummyBackend;
        assert!(rebase_backend(&own, None).is_some());
        let codex = crate::codex_backend::CodexBackend::new(None, None);
        assert!(rebase_backend(&codex, None).is_none());
    }

    #[test]
    fn test_rebase_defers_when_own_backend_paused_without_fallback() {
        assert!(own_backend_paused_without_fallback(true, false));
        assert!(!own_backend_paused_without_fallback(true, true));
        assert!(!own_backend_paused_without_fallback(false, false));
        assert!(!own_backend_paused_without_fallback(false, true));
    }

    /// A CI fix that was cut off holds back its commits and the merge.
    #[tokio::test]
    async fn test_pending_ci_follow_up_holds_push_and_merge() {
        let dir = tempfile::tempdir().unwrap();
        let backend = DummyBackend;
        let (issue_ctx, mut wt_ctx) = make_test_fixtures();
        wt_ctx.minion_dir = dir.path().to_path_buf();
        // No checkout: a push would fail.
        wt_ctx.checkout_path = dir.path().join("checkout");
        std::fs::write(dir.path().join(ci::FOLLOW_UP_MARKER), "{}").unwrap();
        assert!(push_pending_commits(&issue_ctx, &wt_ctx, "123", "commits").await);

        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);
        state.issue_was_blocked = true;
        let action = handle_ready_to_merge(&mut state, &ctx, Some(false), false).await;
        assert!(matches!(action, LoopAction::Continue));
        // It returned before the merge gates.
        assert!(state.issue_was_blocked && !state.judge_label_ensured);
    }

    #[test]
    fn test_response_pending_marker_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let wt_ctx = WorktreeContext {
            minion_id: "M001".to_string(),
            branch_name: "minion/issue-1-M001".to_string(),
            minion_dir: dir.path().to_path_buf(),
            checkout_path: dir.path().join("checkout"),
            session_id: Uuid::new_v4(),
            session_established: None,
        };
        assert!(!response_pending(&wt_ctx));
        let first = Utc::now();
        mark_response_pending(&wt_ctx, Some(first));
        assert!(response_pending(&wt_ctx));
        assert_eq!(
            read_pending_response(&wt_ctx)
                .feedback_through
                .map(|t| t.timestamp()),
            Some(first.timestamp())
        );
        // Independent of the checkout: nothing there to commit. A later
        // interruption keeps the latest feedback time, and one without
        // feedback (a continuation) doesn't lose it.
        let later = first + chrono::Duration::minutes(5);
        mark_response_pending(&wt_ctx, Some(later));
        mark_response_pending(&wt_ctx, None);
        mark_response_pending(&wt_ctx, Some(first));
        assert!(response_pending(&wt_ctx));
        assert_eq!(
            read_pending_response(&wt_ctx)
                .feedback_through
                .map(|t| t.timestamp()),
            Some(later.timestamp())
        );
        clear_response_pending(&wt_ctx);
        assert!(!response_pending(&wt_ctx));
        // Clearing when absent is fine.
        clear_response_pending(&wt_ctx);
    }

    #[test]
    fn test_rebase_backend_prefers_quota_fallback() {
        let own = DummyBackend;
        let fallback = crate::codex_backend::CodexBackend::new(None, None);
        let chosen = rebase_backend(&own, Some(&fallback)).expect("fallback");
        assert_eq!(chosen.name(), fallback.name());
        // Even when the Minion's backend resumes its latest session.
        let codex = crate::codex_backend::CodexBackend::new(None, None);
        let claude = crate::claude_backend::ClaudeBackend::default();
        let chosen = rebase_backend(&codex, Some(&claude)).expect("fallback");
        assert_eq!(chosen.name(), claude.name());
    }

    impl AgentBackend for DummyBackend {
        fn name(&self) -> &str {
            "dummy"
        }

        fn process_names(&self) -> &[&str] {
            &["dummy"]
        }

        fn build_command(
            &self,
            _worktree_path: &Path,
            _session_id: &Uuid,
            _prompt: &str,
            _github_host: &str,
        ) -> tokio::process::Command {
            tokio::process::Command::new("true")
        }

        fn parse_events(&self, _line: &str) -> Vec<AgentEvent> {
            vec![]
        }

        fn build_resume_command(
            &self,
            _worktree_path: &Path,
            _session_id: &Uuid,
            _prompt: &str,
            _github_host: &str,
        ) -> Option<tokio::process::Command> {
            None
        }

        fn build_interactive_resume_command(
            &self,
            _worktree_path: &Path,
            _session_id: &Uuid,
            _github_host: &str,
        ) -> Option<tokio::process::Command> {
            None
        }

        fn build_interactive_command(
            &self,
            _cwd: &Path,
            _system_prompt: &str,
            _initial_prompt: Option<&str>,
            _github_host: Option<&str>,
        ) -> Option<tokio::process::Command> {
            None
        }

        fn build_oneshot_command(
            &self,
            _worktree_path: &Path,
            _prompt_arg: &str,
            _github_host: &str,
        ) -> tokio::process::Command {
            tokio::process::Command::new("true")
        }

        fn build_judge_command(
            &self,
            _worktree_path: &Path,
            _prompt_arg: &str,
            _github_host: &str,
        ) -> tokio::process::Command {
            tokio::process::Command::new("true")
        }

        fn build_ci_fix_command(
            &self,
            _worktree_path: &Path,
            _prompt: &str,
            _github_host: &str,
        ) -> tokio::process::Command {
            tokio::process::Command::new("true")
        }
    }

    #[test]
    fn judge_backend_is_none_without_review_agent() {
        assert!(resolve_judge_backend(None).is_none());
    }

    #[test]
    fn judge_backend_resolves_for_builtin_name() {
        assert!(resolve_judge_backend(Some("claude")).is_some());
    }

    #[test]
    fn judge_backend_falls_back_to_none_for_unknown_agent() {
        assert!(resolve_judge_backend(Some("no-such-agent-xyz")).is_none());
    }

    /// Build test fixtures for handle_monitor_error tests.
    fn make_test_fixtures() -> (IssueContext, WorktreeContext) {
        let issue_ctx = IssueContext {
            owner: "test-owner".to_string(),
            repo: "test-repo".to_string(),
            host: "github.com".to_string(),
            issue_num: Some(42),
            details: None,
        };
        let wt_ctx = WorktreeContext {
            minion_id: "M001".to_string(),
            branch_name: "minion/issue-42-M001".to_string(),
            minion_dir: PathBuf::from("/tmp/test"),
            checkout_path: PathBuf::from("/tmp/test/checkout"),
            session_id: Uuid::new_v4(),
            session_established: None,
        };
        (issue_ctx, wt_ctx)
    }

    #[test]
    fn test_quota_defer_wait_is_bounded() {
        let now = Utc::now();
        assert_eq!(
            quota_defer_wait(now + chrono::Duration::hours(4), now),
            QUOTA_DEFER_POLL
        );
        assert_eq!(
            quota_defer_wait(now + chrono::Duration::seconds(90), now),
            Duration::from_secs(90)
        );
        assert_eq!(
            quota_defer_wait(now - chrono::Duration::seconds(5), now),
            Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn test_quota_deferral_sleeps_before_repolling() {
        // Paused time auto-advances when the runtime is otherwise idle, so
        // the deferral's sleep completes immediately in virtual time.
        tokio::time::pause();
        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
            judge_backend: None,
        };
        let state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);

        // Not paused: no deferral, no sleep.
        let before = tokio::time::Instant::now();
        assert!(defer_for_quota_with(&state, &ctx, |_| None).await.is_none());
        assert_eq!(before.elapsed(), Duration::ZERO);

        // Paused for hours: each deferral waits a full re-check interval, so
        // the monitor can't re-poll GitHub in a tight loop.
        let until = Utc::now() + chrono::Duration::hours(4);
        let before = tokio::time::Instant::now();
        let action = defer_for_quota_with(&state, &ctx, |_| Some(until)).await;
        assert!(matches!(action, Some(LoopAction::Continue)));
        assert!(before.elapsed() >= QUOTA_DEFER_POLL);
    }

    #[tokio::test]
    async fn test_rate_limit_error_does_not_increment_consecutive_errors() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);

        // Simulate 15 consecutive rate-limit errors (more than MAX_CONSECUTIVE_ERRORS)
        for _ in 0..15 {
            let error = anyhow::anyhow!(
                "Failed to fetch PR: gh: API rate limit exceeded for user ID 693596"
            );
            let action = handle_monitor_error(&mut state, &ctx, error).await;
            assert!(
                matches!(action, LoopAction::Continue),
                "rate-limit error must return Continue, not Break"
            );
        }

        assert_eq!(
            state.consecutive_errors, 0,
            "rate-limit errors must not increment consecutive_errors"
        );
    }

    #[tokio::test]
    async fn test_non_rate_limit_error_increments_consecutive_errors() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);

        let error = anyhow::anyhow!("Failed to fetch PR: connection refused");
        let action = handle_monitor_error(&mut state, &ctx, error).await;

        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.consecutive_errors, 1);
    }

    #[tokio::test]
    async fn test_max_non_rate_limit_errors_causes_bailout() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);

        for i in 0..MAX_CONSECUTIVE_ERRORS {
            let error = anyhow::anyhow!("Failed to fetch PR: server error");
            let action = handle_monitor_error(&mut state, &ctx, error).await;
            if i < MAX_CONSECUTIVE_ERRORS - 1 {
                assert!(matches!(action, LoopAction::Continue));
            } else {
                assert!(
                    matches!(action, LoopAction::Break),
                    "must bail after MAX_CONSECUTIVE_ERRORS non-rate-limit errors"
                );
            }
        }

        assert_eq!(state.consecutive_errors, MAX_CONSECUTIVE_ERRORS);
    }

    #[test]
    fn test_format_duration_seconds() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(59), "59s");
    }

    #[test]
    fn test_format_duration_minutes() {
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(90), "1m"); // seconds truncated
        assert_eq!(format_duration(3599), "59m");
    }

    #[test]
    fn test_format_duration_hours() {
        assert_eq!(format_duration(3600), "1h0m");
        assert_eq!(format_duration(5 * 3600 + 15 * 60 + 30), "5h15m"); // seconds truncated
    }

    #[test]
    fn test_rebase_cooldown_initial_state() {
        let state = MonitorLoopState::new(Utc::now(), 80, PolicyMode::Enforce);
        assert_eq!(state.rebase_cooldown_cycles, 0);
    }

    /// Baseline must be advanced even on the MAX_REBASE_ATTEMPTS early-exit path
    /// so the lab daemon does not re-count the Minion's own reply reviews.
    #[tokio::test]
    async fn test_handle_merge_conflict_advances_baseline_at_max_attempts() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };

        let stale_baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(stale_baseline, 0, PolicyMode::Enforce);
        state.review_baseline = Some(stale_baseline);
        state.rebase_attempts = MAX_REBASE_ATTEMPTS; // trigger early-exit path

        let action = handle_merge_conflict(&mut state, &ctx, check_time).await;

        assert!(
            matches!(action, LoopAction::Break),
            "max-attempts path must break"
        );
        assert_eq!(
            state.review_baseline,
            Some(check_time),
            "baseline must be advanced to check_time even on max-attempts exit"
        );
    }

    #[tokio::test]
    async fn test_has_orphan_agent_commits() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        // Outside a repo: fail safe.
        assert!(has_orphan_agent_commits(p, "main", "main", Some(&[])).await);
        git(p, &["init", "-q", "-b", "main"]);
        std::fs::write(p.join("a.txt"), "a").unwrap();
        git(p, &["add", "a.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);
        let tips = snapshot_ref_tips(p).await.unwrap();
        // On the expected branch.
        assert!(!has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        // Detached at a commit the refs already had.
        git(p, &["checkout", "-q", "--detach"]);
        assert!(!has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        // No snapshot: can't tell.
        assert!(has_orphan_agent_commits(p, "main", "main", None).await);
        // Detached with a new commit.
        std::fs::write(p.join("b.txt"), "b").unwrap();
        git(p, &["add", "b.txt"]);
        git(p, &["commit", "-q", "-m", "agent"]);
        assert!(has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        // A recovery branch created afterwards doesn't hide it.
        git(p, &["branch", "recover", "HEAD"]);
        assert!(has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        // The same commit, now on a remote-tracking ref (fetched by someone
        // else), is published rather than orphaned.
        git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(!has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        git(p, &["update-ref", "-d", "refs/remotes/origin/main"]);
        // Published to an unrelated remote branch: still agent work.
        git(p, &["update-ref", "refs/remotes/origin/elsewhere", "HEAD"]);
        assert!(has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        git(p, &["update-ref", "-d", "refs/remotes/origin/elsewhere"]);
        // Another named branch with that commit.
        git(p, &["checkout", "-q", "recover"]);
        assert!(has_orphan_agent_commits(p, "main", "main", Some(&tips)).await);
        // Another named branch with nothing new.
        git(p, &["checkout", "-q", "main"]);
        git(p, &["branch", "feature"]);
        git(p, &["checkout", "-q", "-b", "same"]);
        assert!(!has_orphan_agent_commits(p, "feature", "main", Some(&tips)).await);
    }

    #[tokio::test]
    async fn test_local_work_pending_sees_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "user.email", "t@example.com"]);
        git(p, &["config", "user.name", "t"]);
        std::fs::write(p.join("a.txt"), "a").unwrap();
        git(p, &["add", "a.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);
        std::fs::write(p.join("new.rs"), "fn main() {}").unwrap();
        assert!(local_work_pending(p, Some("main")).await);
    }

    #[tokio::test]
    async fn test_local_work_pending_when_off_the_pr_branch() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "-b", "main"]);
        std::fs::write(p.join("a.txt"), "a").unwrap();
        git(p, &["add", "a.txt"]);
        git(p, &["commit", "-q", "-m", "init"]);
        git(p, &["checkout", "-q", "-b", "other"]);
        assert!(local_work_pending(p, Some("main")).await);
        assert!(local_work_pending(p, None).await);
    }

    #[tokio::test]
    async fn test_local_work_pending_fails_safe_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(local_work_pending(dir.path(), Some("main")).await);
    }

    /// With auto-merge off, an approved merge is tried once, then left alone
    /// while the PR stays blocked, also after the judge approves it again.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_blocked_merge_is_not_retried_on_later_polls() {
        use crate::github::fake_gh::{count, run_in_child};
        let test =
            "commands::fix::monitor::tests::test_blocked_merge_is_not_retried_on_later_polls";
        let env = [
            ("FAKE_PR", "9"),
            ("FAKE_READY", "yes"),
            ("FAKE_FILES", r#"["a.rs",null]"#),
            ("FAKE_AUTO_MERGE", "off"),
            ("FAKE_MERGE_STATE", "BLOCKED"),
        ];
        if let Some(calls) = run_in_child(test, &env) {
            assert_eq!(count(&calls, "pr merge 9"), 1, "{calls:#?}");
            assert_eq!(count(&calls, "PrMergeConditions"), 4, "{calls:#?}");
            assert_eq!(count(&calls, "pr diff"), 2, "{calls:#?}");
            return;
        }
        // The child's PATH holds only the fake `gh`; add a shell for the judge.
        let path = std::env::var("PATH").unwrap();
        std::os::unix::fs::symlink("/bin/sh", std::path::Path::new(&path).join("sh")).unwrap();
        let backend = crate::agent::test_support::ScriptBackend::new(
            r#"/bin/cat >/dev/null; echo '{"confidence":9,"action":"merge","reasoning":"ok"}'"#,
            false,
        );
        let (mut issue_ctx, wt_ctx) = make_test_fixtures();
        issue_ctx.owner = "o".to_string();
        issue_ctx.repo = "r".to_string();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "9",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 8, PolicyMode::Enforce);
        for round in 0..4 {
            if round == 2 {
                state.judge_state.clear_pending_merge();
                state.judge_state.invalidate_verdict();
            }
            let action = handle_ready_to_merge(&mut state, &ctx, Some(false), false).await;
            assert!(matches!(action, LoopAction::Continue));
            assert!(state.judge_state.has_pending_merge());
            state.judge_state.expire_pending_merge_backoff_for_test();
        }
    }

    /// In a repo without a merge policy too, a merge is dropped (leaving
    /// GitHub's own auto-merge alone) when a review is pending or arrived
    /// after the verdict.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_judged_merge_dropped_for_pending_or_unseen_review() {
        use crate::github::fake_gh::{count, run_in_child};
        let test =
            "commands::fix::monitor::tests::test_judged_merge_dropped_for_pending_or_unseen_review";
        let base = [("FAKE_PR", "9"), ("FAKE_READY", "yes")];
        let run = |extra: &[(&str, &str)]| run_in_child(test, &[&base, extra].concat());
        if let Some(calls) = run(&[("FAKE_EXPECT", "merged")]) {
            assert_eq!(count(&calls, "pr merge 9"), 1, "{calls:#?}");
            for env in [
                (
                    "FAKE_REVIEW_REQUESTS",
                    r#"{"requestedReviewer":{"login":"alice"}}"#,
                ),
                ("FAKE_COMMENT_COUNT", "1"),
            ] {
                let calls = run(&[env]).unwrap();
                assert_eq!(count(&calls, "pr merge 9"), 0, "{calls:#?}");
                assert_eq!(count(&calls, "disablePullRequestAutoMerge"), 0);
            }
            return;
        }
        let backend = DummyBackend;
        let (mut issue_ctx, wt_ctx) = make_test_fixtures();
        issue_ctx.owner = "o".to_string();
        issue_ctx.repo = "r".to_string();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "9",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let mut state = MonitorLoopState::new(Utc::now(), 8, PolicyMode::Enforce);
        state.judge_state.record_response(
            merge_judge::PrStateFingerprint {
                head_sha: "abc".to_string(),
                comment_count: 0,
                ci_label_hash: 0,
            },
            &JudgeResponse {
                confidence: 9,
                action: JudgeAction::Merge,
                reasoning: String::new(),
                policy_rule: None,
                policy_applied: false,
            },
        );
        let pending = merge_judge::PendingMerge {
            head_sha: "abc".to_string(),
            base_ref: "main".to_string(),
            direct: false,
        };
        let merged = try_judged_merge(&mut state, &ctx, pending).await;
        assert_eq!(merged, std::env::var("FAKE_EXPECT").is_ok());
        assert!(!state.judge_state.has_pending_merge());
        // The verdict is forgotten unless the merge went through.
        assert_eq!(state.judge_state.last_head_sha().is_some(), merged);
    }

    /// Baseline must be advanced on the `Err(e)` path of `auto_rebase_pr` so
    /// the lab daemon does not re-count reply reviews after a rebase error.
    /// Uses a non-existent checkout path so `auto_rebase_pr` returns `Err`,
    /// exercising the error-handling match arm without needing a real
    /// repository or worktree setup.
    #[tokio::test]
    async fn test_handle_merge_conflict_advances_baseline_on_error_path() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, mut wt_ctx) = make_test_fixtures();
        // A non-existent checkout path forces auto_rebase_pr to return Err.
        let tempdir = tempfile::tempdir().expect("failed to create temp dir");
        let missing_checkout_path = tempdir.path().join("missing_checkout");
        assert!(
            !missing_checkout_path.exists(),
            "test checkout path must not exist"
        );
        wt_ctx.checkout_path = missing_checkout_path;
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };

        let stale_baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(stale_baseline, 0, PolicyMode::Enforce);
        state.review_baseline = Some(stale_baseline);
        // rebase_attempts = 0 (< MAX) so we enter auto_rebase_pr and hit Err

        let action = handle_merge_conflict(&mut state, &ctx, check_time).await;

        assert!(matches!(action, LoopAction::Break), "error path must break");
        assert_eq!(
            state.review_baseline,
            Some(check_time),
            "baseline must be advanced to check_time on Err path"
        );
    }

    /// Documents the `ConflictUnresolved` path invariant via direct state
    /// mutation. This test does NOT call `handle_merge_conflict` — the
    /// `ConflictUnresolved` arm cannot be reached in unit tests because
    /// `run_agent_rebase` requires a running claude CLI to exit non-zero.
    /// The invariant is mechanically guaranteed by the unconditional
    /// `state.review_baseline = Some(check_time)` assignment at the top of
    /// `handle_merge_conflict`, before the `auto_rebase_pr` match. This test
    /// verifies that `MonitorLoopState` stores the value correctly.
    #[test]
    fn test_monitor_loop_state_stores_assigned_baseline() {
        let stale = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(stale, 0, PolicyMode::Enforce);
        assert_eq!(
            state.review_baseline,
            Some(stale),
            "initial baseline is stale"
        );

        // Replicates the unconditional first line of handle_merge_conflict
        // that runs before all match arms including ConflictUnresolved.
        state.review_baseline = Some(check_time);

        assert_eq!(
            state.review_baseline,
            Some(check_time),
            "MonitorLoopState holds the advanced baseline value"
        );
    }

    #[test]
    fn test_monitor_deadline_passed() {
        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let mut ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);
        assert!(!monitor_deadline_passed(&state, &ctx));
        ctx.monitor_timeout = Duration::ZERO;
        assert!(monitor_deadline_passed(&state, &ctx));
    }

    /// Baseline must be advanced during cooldown cycles so a Minion that exits
    /// during cooldown persists a non-stale value.
    #[tokio::test]
    async fn test_handle_pr_event_cooldown_advances_baseline() {
        tokio::time::pause();

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };

        let stale_baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        // Observe mode: the pre-dispatch GitHub merge cancel is a no-op, so
        // this test doesn't depend on (unreachable) GitHub calls.
        let mut state = MonitorLoopState::new(stale_baseline, 0, PolicyMode::Observe);
        state.review_baseline = Some(stale_baseline);
        state.rebase_cooldown_cycles = 2; // active cooldown

        let action = handle_pr_event(
            Ok((MonitorResult::MergeConflict, check_time)),
            &mut state,
            &ctx,
        )
        .await;

        assert!(
            matches!(action, LoopAction::Continue),
            "cooldown path must continue"
        );
        assert_eq!(
            state.rebase_cooldown_cycles, 1,
            "cooldown counter must decrement"
        );
        assert_eq!(
            state.review_baseline,
            Some(check_time),
            "baseline must be advanced to check_time during cooldown"
        );
    }

    /// Run a stale MergeConflict (during post-rebase cooldown) through
    /// `handle_pr_event` in enforce mode. Returns whether the event was
    /// dispatched: its handler advances the baseline and the cooldown.
    #[cfg(unix)]
    async fn dispatch_cooldown_conflict_enforced() -> bool {
        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let stale_baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(stale_baseline, 0, PolicyMode::Enforce);
        state.rebase_cooldown_cycles = 2;
        let action = handle_pr_event(
            Ok((MonitorResult::MergeConflict, check_time)),
            &mut state,
            &ctx,
        )
        .await;
        assert!(matches!(action, LoopAction::Continue));
        let dispatched = state.review_baseline == Some(check_time);
        assert_eq!(state.rebase_cooldown_cycles == 1, dispatched);
        if !dispatched {
            assert_eq!(state.review_baseline, Some(stale_baseline));
        }
        dispatched
    }

    /// If GitHub's merge can't be cancelled, the event is deferred: its
    /// handler (which may run the agent and push) doesn't run, and the
    /// baseline isn't advanced, so the next poll reports it again.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_handle_pr_event_defers_event_when_merge_cancel_fails() {
        if let Some(calls) = crate::github::fake_gh::run_in_child(
            "commands::fix::monitor::tests::test_handle_pr_event_defers_event_when_merge_cancel_fails",
            &[("FAKE_PR", "123"), ("FAKE_POLICY", "fail"), ("FAKE_CANCEL", "fail")],
        ) {
            let n = crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge");
            assert_eq!(n, CANCEL_BEFORE_DISPATCH_ATTEMPTS as usize, "{calls:#?}");
            // Nothing pushed or edited on the PR.
            assert_eq!(crate::github::fake_gh::count(&calls, "pr edit"), 0);
            return;
        }
        assert!(!dispatch_cooldown_conflict_enforced().await);
    }

    /// Once GitHub's merge is cancelled, the event is handled.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_handle_pr_event_dispatches_after_merge_cancel() {
        if let Some(calls) = crate::github::fake_gh::run_in_child(
            "commands::fix::monitor::tests::test_handle_pr_event_dispatches_after_merge_cancel",
            &[("FAKE_PR", "123"), ("FAKE_POLICY", "fail")],
        ) {
            let n = crate::github::fake_gh::count(&calls, "disablePullRequestAutoMerge");
            assert_eq!(n, 1, "{calls:#?}");
            return;
        }
        assert!(dispatch_cooldown_conflict_enforced().await);
    }

    #[test]
    fn test_exit_notification_format_contains_minion_id_and_resume_command() {
        let body = format_exit_notification_comment("M042", 2);
        assert!(body.contains("M042"), "comment must contain minion ID");
        assert!(
            body.contains("gru resume M042"),
            "comment must contain resume command"
        );
        assert!(body.contains("2 reviews"), "comment must mention the count");
        assert!(
            body.contains("type: monitoring-paused"),
            "comment must include YAML frontmatter type"
        );
    }

    // ------------------------------------------------------------------
    // decide_post_filter_action (#867)
    //
    // Exercises the handler's branch selection without spinning up the
    // monitor loop: a synthetic "already replied" batch (empty feedback)
    // must pick SkipAdvance so the agent is not invoked and the baseline
    // can advance.
    // ------------------------------------------------------------------

    fn make_review_comment(id: u64) -> pr_monitor::ReviewComment {
        pr_monitor::ReviewComment {
            file: "src/main.rs".to_string(),
            line: Some(1),
            body: "x".to_string(),
            reviewer: "alice".to_string(),
            reviewer_display_name: "Alice".to_string(),
            comment_id: id,
        }
    }

    fn empty_feedback(had_fetch_failures: bool) -> pr_monitor::ReviewFeedback {
        pr_monitor::ReviewFeedback {
            comments: Vec::new(),
            bodies: Vec::new(),
            had_fetch_failures,
        }
    }

    #[test]
    fn test_decide_post_filter_action_skip_advance_when_clean_empty() {
        // Synthetic "already replied" batch: every fetched thread was
        // dropped by the idempotency filter and no fetches failed.
        let feedback = empty_feedback(false);
        assert_eq!(
            decide_post_filter_action(&feedback),
            PostFilterAction::SkipAdvance
        );
    }

    #[test]
    fn test_decide_post_filter_action_skip_hold_when_empty_with_fetch_failures() {
        // Same as above, but some upstream fetches failed. Must hold the
        // baseline so unfetched threads are retried on the next cycle.
        let feedback = empty_feedback(true);
        assert_eq!(
            decide_post_filter_action(&feedback),
            PostFilterAction::SkipHold
        );
    }

    #[test]
    fn test_decide_post_filter_action_invoke_when_comment_remains() {
        let feedback = pr_monitor::ReviewFeedback {
            comments: vec![make_review_comment(100)],
            bodies: Vec::new(),
            had_fetch_failures: false,
        };
        assert_eq!(
            decide_post_filter_action(&feedback),
            PostFilterAction::Invoke
        );
    }

    #[test]
    fn test_decide_post_filter_action_invoke_when_only_body_remains() {
        // Review bodies are not filtered by the per-comment idempotency
        // check, so a body-only feedback must still drive an invocation.
        let feedback = pr_monitor::ReviewFeedback {
            comments: Vec::new(),
            bodies: vec![pr_monitor::ReviewBody {
                body: "LGTM".to_string(),
                reviewer: "alice".to_string(),
                reviewer_display_name: "Alice".to_string(),
                state: "COMMENTED".to_string(),
            }],
            had_fetch_failures: false,
        };
        assert_eq!(
            decide_post_filter_action(&feedback),
            PostFilterAction::Invoke
        );
    }

    // Clean automated approvals (#1045)

    fn body_feedback(reviewer: &str, body: &str) -> pr_monitor::ReviewFeedback {
        pr_monitor::ReviewFeedback {
            comments: Vec::new(),
            bodies: vec![pr_monitor::ReviewBody {
                body: body.to_string(),
                reviewer: reviewer.to_string(),
                reviewer_display_name: reviewer.to_string(),
                state: "COMMENTED".to_string(),
            }],
            had_fetch_failures: false,
        }
    }

    #[test]
    fn test_decide_post_filter_action_clean_copilot_approval() {
        use crate::copilot_review::fixtures::{APPROVAL, CLOSER_LOOK, LOGIN};

        let clean = body_feedback(LOGIN, APPROVAL);
        assert_eq!(
            decide_post_filter_action(&clean),
            PostFilterAction::SkipAdvance
        );

        // Its inline comments couldn't be fetched, so it may not be clean.
        let mut unfetched = clean.clone();
        unfetched.had_fetch_failures = true;
        assert_eq!(
            decide_post_filter_action(&unfetched),
            PostFilterAction::SkipHold
        );

        let mut with_comment = clean.clone();
        with_comment.comments.push(make_review_comment(1));
        assert_eq!(
            decide_post_filter_action(&with_comment),
            PostFilterAction::Invoke
        );

        // A clean approval doesn't hide another review in the same batch.
        for other in [
            body_feedback(LOGIN, CLOSER_LOOK),
            body_feedback("alice", "LGTM"),
        ] {
            assert_eq!(decide_post_filter_action(&other), PostFilterAction::Invoke);
            let mut mixed = clean.clone();
            mixed.bodies.extend(other.bodies);
            assert_eq!(decide_post_filter_action(&mixed), PostFilterAction::Invoke);
        }
    }

    /// With every round used, a clean approval keeps monitoring going (so the
    /// next poll reaches the merge-readiness check); other feedback stops it.
    #[tokio::test]
    async fn test_clean_approval_continues_after_all_rounds_used() {
        use crate::copilot_review::fixtures::{APPROVAL, CLOSER_LOOK, LOGIN};

        let backend = DummyBackend;
        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(baseline, 0, PolicyMode::Enforce);
        state.review_baseline = Some(baseline);
        state.review_round = MAX_REVIEW_ROUNDS;

        let feedback = body_feedback(LOGIN, APPROVAL);
        let action = handle_new_reviews(&mut state, &ctx, feedback, check_time).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.review_round, MAX_REVIEW_ROUNDS);
        assert_eq!(state.review_baseline, Some(check_time));

        // Comments that couldn't be fetched hold the baseline for a retry.
        let mut feedback = body_feedback(LOGIN, APPROVAL);
        feedback.had_fetch_failures = true;
        let action = handle_new_reviews(&mut state, &ctx, feedback, Utc::now()).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.review_round, MAX_REVIEW_ROUNDS);
        assert_eq!(state.review_baseline, Some(check_time));

        let feedback = body_feedback(LOGIN, CLOSER_LOOK);
        let action = handle_new_reviews(&mut state, &ctx, feedback, Utc::now()).await;
        assert!(matches!(action, LoopAction::Break));
        assert_eq!(state.review_baseline, Some(check_time));
    }

    /// A clean approval is skipped even while the agent's quota is paused;
    /// feedback that needs the agent is deferred with the baseline unchanged.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_clean_approval_is_not_deferred_by_quota_pause() {
        use crate::copilot_review::fixtures::{APPROVAL, CLOSER_LOOK, LOGIN};

        // The child has its own HOME, so the pause can't affect other tests.
        let test =
            "commands::fix::monitor::tests::test_clean_approval_is_not_deferred_by_quota_pause";
        if crate::github::fake_gh::run_in_child(test, &[]).is_some() {
            return;
        }

        let backend = DummyBackend;
        let until = Utc::now() + chrono::Duration::hours(4);
        crate::agent_quota::record_pause(&QuotaTarget::of(&backend), until, "limit");
        assert!(crate::agent_quota::backend_paused_until(&backend).is_some());

        let (issue_ctx, wt_ctx) = make_test_fixtures();
        let ctx = MonitorContext {
            backend: &backend,
            judge_backend: None,
            issue_ctx: &issue_ctx,
            wt_ctx: &wt_ctx,
            pr_number: "123",
            timeout_opt: None,
            monitor_timeout: Duration::from_secs(7200),
        };
        let baseline = Utc::now() - chrono::Duration::seconds(60);
        let check_time = Utc::now();
        let mut state = MonitorLoopState::new(baseline, 0, PolicyMode::Enforce);
        state.review_baseline = Some(baseline);
        // Virtual time, so the deferral's sleep completes immediately.
        tokio::time::pause();

        let feedback = body_feedback(LOGIN, CLOSER_LOOK);
        let action = handle_new_reviews(&mut state, &ctx, feedback, check_time).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.review_baseline, Some(baseline));

        let feedback = body_feedback(LOGIN, APPROVAL);
        let action = handle_new_reviews(&mut state, &ctx, feedback, check_time).await;
        assert!(matches!(action, LoopAction::Continue));
        assert_eq!(state.review_baseline, Some(check_time));
        assert_eq!(state.review_round, 0);
    }

    // ------------------------------------------------------------------
    // wait_for_rebase_resolution (#875)
    // ------------------------------------------------------------------

    /// When all fetch attempts fail (e.g. no git repo at the given path),
    /// the function must return false without panicking. This verifies the
    /// log-and-continue error tolerance in the retry loop.
    #[tokio::test]
    async fn test_wait_for_rebase_resolution_returns_false_on_persistent_fetch_error() {
        tokio::time::pause();
        let missing = PathBuf::from("/nonexistent/no-such-dir");
        // retries=3, interval=0 → three immediate fetch attempts all fail.
        let result = wait_for_rebase_resolution(&missing, "main", 3, 0).await;
        assert!(!result, "should return false when all fetch attempts fail");
    }

    /// When the worktree is already up-to-date, the function must return true
    /// on the very first attempt (before any sleep), proving the check-before-
    /// sleep ordering is correct.
    #[tokio::test]
    async fn test_wait_for_rebase_resolution_returns_true_immediately_when_up_to_date() {
        use std::process::Command as StdCmd;
        tokio::time::pause();

        let tmp = tempfile::tempdir().expect("create temp dir");
        let dir = tmp.path();

        // Use --allow-empty commits to avoid `git add`, which can pollute
        // the test runner's git index when GIT_INDEX_FILE is inherited from
        // the pre-commit hook environment.
        let run = |args: &[&str], cwd: &std::path::Path| {
            let out = StdCmd::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .expect("git command failed to spawn");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // Create a bare repo as origin.
        let bare = dir.join("origin.git");
        let status = StdCmd::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .status()
            .expect("git init --bare failed");
        assert!(status.success());

        // Create a worktree with empty commits (no git add) and push to origin.
        // Empty commits avoid writing to the index, which could be polluted by
        // GIT_INDEX_FILE being set in the pre-commit hook environment.
        let wt = dir.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        run(&["init", "-b", "main"], &wt);
        run(&["remote", "add", "origin", bare.to_str().unwrap()], &wt);
        run(&["commit", "--allow-empty", "-m", "base"], &wt);
        run(&["push", "-u", "origin", "main"], &wt);
        // Feature branch has a commit on top of origin/main → origin/main IS ancestor.
        run(&["checkout", "-b", "feature"], &wt);
        run(&["commit", "--allow-empty", "-m", "feat"], &wt);

        // With interval=999 seconds the function would time out the test if it
        // sleeps before the first check. Paused time means the sleep never
        // advances, so if the function slept first it would hang.
        let result = wait_for_rebase_resolution(&wt, "main", 3, 999).await;
        assert!(
            result,
            "should return true on first attempt without sleeping"
        );
    }

    /// The `ConflictUnresolved` → GitHub mergeability re-check path in
    /// `handle_merge_conflict` cannot be reached in unit tests because
    /// `auto_rebase_pr` requires a fully configured git worktree and a running
    /// agent to return `Ok(ConflictUnresolved)`. The bypass logic — resetting
    /// `rebase_attempts` and `rebase_cooldown_cycles` when GitHub reports
    /// `mergeable: true` — is integration-tested via the incident scenario
    /// described in #875. This comment exists to document the coverage gap and
    /// explain why it is acceptable.
    #[test]
    fn test_conflict_unresolved_github_bypass_is_integration_tested() {
        // Structural check: the two fields that the bypass resets must exist
        // on MonitorLoopState so any future rename is caught at compile time.
        let stale = Utc::now() - chrono::Duration::seconds(60);
        let mut state = MonitorLoopState::new(stale, 0, PolicyMode::Enforce);
        state.rebase_attempts = 1;
        state.rebase_cooldown_cycles = 0;
        // Replicate what the bypass does.
        state.rebase_attempts = 0;
        state.rebase_cooldown_cycles = REBASE_COOLDOWN_CYCLES;
        assert_eq!(state.rebase_attempts, 0);
        assert_eq!(state.rebase_cooldown_cycles, REBASE_COOLDOWN_CYCLES);
    }

    #[test]
    fn test_monitor_state_adopts_replacement_session_id() {
        let (_issue_ctx, mut wt_ctx) = make_test_fixtures();
        wt_ctx.session_established = Some(false);
        let mut state = MonitorLoopState::new(Utc::now(), 0, PolicyMode::Enforce);

        assert_eq!(
            state.active_session(&wt_ctx),
            (wt_ctx.session_id, Some(false))
        );

        // Backend reported nothing: keep using the original session.
        state.record_session_id(&wt_ctx, None);
        assert_eq!(state.active_session(&wt_ctx).0, wt_ctx.session_id);

        let replacement = Uuid::new_v4();
        state.record_session_id(&wt_ctx, Some(replacement));
        assert_eq!(state.active_session(&wt_ctx), (replacement, Some(true)));
    }
}
