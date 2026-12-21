//! Executing an approved merge: direct, auto-merge, or merge queue.

use super::*;

/// True if the PR's current head and base are what the approval covered.
pub(super) fn approval_matches(pending: &PendingMerge, head: &str, base: &str) -> bool {
    pending.head_sha == head && pending.base_ref == base
}

/// Build `gh pr merge --auto` arguments for a judge-approved merge in a repo
/// without a merge policy (the pre-policy behavior), pinned to `head_sha`.
pub(super) fn auto_merge_command_args(
    pr_number: &str,
    repo_full: &str,
    head_sha: &str,
) -> Vec<String> {
    [
        "pr",
        "merge",
        pr_number,
        "--squash",
        "--auto",
        "--match-head-commit",
        head_sha,
        "-R",
        repo_full,
    ]
    .iter()
    .map(|a| a.to_string())
    .collect()
}

/// Merge (or queue auto-merge for) a judge-approved PR, pinned to its head.
///
/// `pending.direct` (used when a merge policy applies) never creates an
/// auto-merge request, since one would survive later pushes the judge never
/// saw. It merges through the REST merge endpoint pinned with `sha`, or, on
/// branches that require a merge queue, enqueues with `expectedHeadOid`.
/// Both either act on the approved head or fail; the caller retries while
/// the head is unchanged. GitHub drops a queued PR when new commits land.
///
/// `judged` is the state holding the verdict behind this merge, or `None` if
/// no judge was needed. With it, feedback newer than the verdict also stops
/// the merge.
pub(crate) async fn merge_pr(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    judged: Option<&JudgeState>,
) -> Result<MergeOutcome> {
    // Final gate, right before merging or enqueueing. The judge can run for
    // minutes after the caller's readiness check, so re-check everything
    // live: the SHA pin covers the head but not the base; a human may have
    // added a hold; CI or an approval may have changed.
    let pr_num: u64 = pr_number
        .parse()
        .with_context(|| format!("Invalid PR number {pr_number}"))?;
    // If a peer Minion has signalled a core rate-limit pause, the checks below
    // would sleep through it and then act on pre-wait results. Defer instead;
    // the caller retries while the head is unchanged.
    if crate::shared_rate_limit::read_rate_limit_until(host).is_some() {
        log::info!("Deferring merge of PR #{pr_number}: GitHub rate limit pause active");
        return Ok(MergeOutcome::Deferred);
    }
    // Gru's readiness check doesn't cover every branch-protection rule.
    // GitHub's mergeStateStatus does, and unlike the merge API's own
    // enforcement it still applies when the token can bypass rules. Read it
    // once up front, retrying while it's `UNKNOWN` (GitHub computes it lazily
    // after a push), so a held PR bails before the slower readiness checks.
    if pending.direct {
        let state =
            fetch_merge_state(host, owner, repo, pr_number, MERGE_STATE_UNKNOWN_ATTEMPTS).await?;
        require_mergeable_state(host, owner, repo, pr_number, pending, &state).await?;
    }
    let validation_started = std::time::Instant::now();
    let crate::merge_readiness::ReadinessAtHead {
        readiness,
        head_sha: readiness_head,
    } = crate::merge_readiness::check_merge_readiness_live(host, owner, repo, pr_num)
        .await
        .context("Failed to re-check merge readiness")?;
    // The validation straddled a rate-limit wait or slow retries: the CI and
    // approval results may be stale. Re-validate on the next attempt.
    if validation_started.elapsed() > Duration::from_secs(60) {
        log::info!("Deferring merge of PR #{pr_number}: validation went stale");
        return Ok(MergeOutcome::Deferred);
    }
    finish_merge(
        host,
        owner,
        repo,
        pr_number,
        pending,
        judged,
        &readiness_head,
        readiness.is_ready(),
    )
    .await
}

/// The last steps of [`merge_pr`], after the readiness check: re-read the
/// merge state, check for pending reviews and unseen feedback, validate the PR gate, then merge
/// or enqueue.
///
/// The gate is fetched last, after the final merge-state read, so a base
/// change or hold label that lands during that request is still seen. Only a
/// head change after the gate is left to the SHA pin on the merge itself.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_merge(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    judged: Option<&JudgeState>,
    readiness_head: &str,
    ready: bool,
) -> Result<MergeOutcome> {
    let repo_full = github::repo_slug(owner, repo);
    // Read the merge state again before acting: the readiness check can
    // wait minutes (retries, rate limits), and a required conversation
    // reopened meanwhile must still block the merge. A single read, so no
    // retry loop sits ahead of the action; `UNKNOWN` holds the merge and the
    // caller retries.
    let merge_state = if pending.direct {
        let state = fetch_merge_state(host, owner, repo, pr_number, 1).await?;
        require_mergeable_state(host, owner, repo, pr_number, pending, &state).await?;
        Some(state)
    } else {
        None
    };
    // A review may have been requested after the verdict.
    let reviews = fetch_pending_reviews(host, owner, repo, pr_number).await?;
    if let ReviewHold::Waiting(who) = reviews.hold(Utc::now()) {
        println!(
            "⏳ Holding merge of PR #{pr_number}: waiting for a requested review from {}",
            who.join(", ")
        );
        return Ok(MergeOutcome::ApprovalOutdated);
    }
    // After the check above, not before: a review submitted in between would
    // settle its request without being counted.
    if let Some(state) = judged {
        if !comments_unchanged_since_verdict(host, owner, repo, pr_number, state).await? {
            println!("💬 PR #{pr_number} got new comments or reviews before merging; re-judging");
            return Ok(MergeOutcome::ApprovalOutdated);
        }
    }
    // Fetched last, immediately before acting.
    let gate = fetch_pr_gate(host, owner, repo, pr_number).await?;
    if let Some(reason) = merge_gate_failure(pending, &gate, readiness_head, ready) {
        anyhow::bail!("Not merging PR #{pr_number}: {reason}");
    }
    if let Some(state) = merge_state {
        let pr_id = gate.pr_id.as_deref();
        if state.merge_queue {
            // Enqueue directly: a REST merge from a bypass-capable token
            // could succeed and skip the queue (and any rule behind BLOCKED).
            enqueue_pr(host, &repo_full, pr_number, &pending.head_sha, pr_id).await?;
            return Ok(MergeOutcome::Queued);
        }
        return direct_merge(host, &repo_full, pr_number, &pending.head_sha, pr_id).await;
    }
    let args = auto_merge_command_args(pr_number, &repo_full, &pending.head_sha);
    let output = github::gh_cli_command(host)
        .args(&args)
        .output()
        .await
        .context("Failed to run gh pr merge")?;
    if !output.status.success() {
        let failure = format!(
            "gh pr merge failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Err(explain_merge_failure(host, owner, repo, pr_number, pending, failure).await);
    }
    report_held_auto_merge(host, owner, repo, pr_number).await;
    Ok(MergeOutcome::AutoMergeQueued)
}

/// Fail if `state` holds a direct merge. A `BLOCKED` PR's error says what is
/// blocking it.
async fn require_mergeable_state(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    state: &LiveMergeState,
) -> Result<()> {
    let Some(reason) = merge_state_failure(state) else {
        return Ok(());
    };
    let failure = format!("Not merging PR #{pr_number}: {reason}");
    if state.status == "BLOCKED" {
        return Err(explain_merge_failure(host, owner, repo, pr_number, pending, failure).await);
    }
    anyhow::bail!(failure)
}

/// What a successful [`merge_pr`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeOutcome {
    /// The PR merged.
    Merged,
    /// The PR was added to (or is already in) the merge queue. It isn't
    /// merged yet: GitHub can drop it (failing queue CI, a push), so callers
    /// keep the approval pending and re-queue it while the head is unchanged.
    Queued,
    /// GitHub auto-merge was enabled (repos without a merge policy).
    AutoMergeQueued,
    /// No merge was attempted (rate-limit pause, or validation went stale).
    /// Not a failure: callers keep the approval and re-check later without
    /// counting it against the merge.
    Deferred,
    /// No merge was attempted: a requested review is pending, or feedback
    /// arrived after the verdict. Callers withdraw the approval
    /// ([`withdraw_superseded_approval`]) and judge again.
    ApprovalOutdated,
}

/// Drop an approval whose verdict predates a review or comment, so the PR is
/// judged again. A direct merge may already sit in the merge queue, so that
/// entry is cancelled too. Any other GitHub merge isn't Gru's (its approval is
/// dropped as soon as Gru enables auto-merge) and is left alone.
pub(crate) async fn withdraw_superseded_approval(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    pending: &PendingMerge,
    state: &mut JudgeState,
) {
    if pending.direct {
        withdraw_approval(host, owner, repo, pr_number, state).await;
    } else {
        state.clear_pending_merge();
        state.invalidate_verdict();
    }
}

/// GitHub's live merge state for a PR, as seen by a direct merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LiveMergeState {
    /// `mergeStateStatus` (`CLEAN`, `BLOCKED`, `BEHIND`, ...).
    pub(super) status: String,
    /// The PR's base branch has a merge queue.
    pub(super) merge_queue: bool,
}

pub(super) const LIVE_MERGE_STATE_QUERY: &str =
    "query($owner: String!, $repo: String!, $n: Int!) { \
     repository(owner: $owner, name: $repo) { pullRequest(number: $n) { \
     mergeStateStatus mergeQueue { id } } } }";

pub(super) fn parse_live_merge_state(json: &str) -> Result<LiveMergeState> {
    let val: serde_json::Value =
        serde_json::from_str(json).context("Failed to parse PR merge state status")?;
    let pr = &val["data"]["repository"]["pullRequest"];
    let status = pr["mergeStateStatus"]
        .as_str()
        .context("PR merge state status is missing")?
        .to_string();
    Ok(LiveMergeState {
        status,
        merge_queue: !pr["mergeQueue"].is_null(),
    })
}

/// Query without `mergeQueue`, for GitHub Enterprise Server versions whose
/// schema lacks that field.
pub(super) const LIVE_MERGE_STATE_QUERY_NO_QUEUE: &str =
    "query($owner: String!, $repo: String!, $n: Int!) { \
     repository(owner: $owner, name: $repo) { pullRequest(number: $n) { mergeStateStatus } } }";

/// How many times to read `mergeStateStatus` while GitHub reports `UNKNOWN`
/// (it computes the value lazily after a push).
pub(super) const MERGE_STATE_UNKNOWN_ATTEMPTS: u32 = 3;

/// True if a GraphQL error says the `mergeQueue` field doesn't exist in the
/// schema. Matches the GraphQL message itself, not just the field name: `gh`
/// errors also echo the command's arguments (query text, repo name), so an
/// unrelated failure could otherwise mention `mergeQueue`.
///
/// This is GitHub's standard GraphQL validation wording. If a GHES release
/// words it differently the fallback never fires and the original error
/// propagates, so the merge fails closed instead of going through unchecked.
pub(super) fn is_missing_merge_queue_field(error: &str) -> bool {
    error
        .to_ascii_lowercase()
        .contains("field 'mergequeue' doesn't exist")
}

/// Read the merge state through `run`, which executes a GraphQL query string
/// and returns the raw response. Falls back to the query without `mergeQueue`
/// when the first one fails.
///
/// The fallback is detected from GraphQL's missing-field message, which
/// depends on how `gh` words a schema error. If that wording changes,
/// the fallback stops triggering and the original error propagates, so the
/// merge fails closed rather than going through unchecked.
pub(super) async fn read_merge_state_once<F, Fut>(run: &mut F) -> Result<LiveMergeState>
where
    F: FnMut(&'static str) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let out = match run(LIVE_MERGE_STATE_QUERY).await {
        Ok(out) => out,
        Err(e) if is_missing_merge_queue_field(&format!("{e:#}")) => {
            run(LIVE_MERGE_STATE_QUERY_NO_QUEUE)
                .await
                .context("Failed to read PR merge state status")?
        }
        Err(e) => return Err(e.context("Failed to read PR merge state status")),
    };
    parse_live_merge_state(&out)
}

/// [`read_merge_state_once`], re-read (up to `attempts` reads in total) while
/// GitHub reports `UNKNOWN`.
pub(super) async fn read_merge_state_with<F, Fut>(
    mut run: F,
    retry_delay: Duration,
    attempts: u32,
) -> Result<LiveMergeState>
where
    F: FnMut(&'static str) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let mut state = read_merge_state_once(&mut run).await?;
    for _ in 1..attempts {
        if state.status != "UNKNOWN" {
            break;
        }
        tokio::time::sleep(retry_delay).await;
        state = read_merge_state_once(&mut run).await?;
    }
    Ok(state)
}

pub(super) async fn fetch_merge_state(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    attempts: u32,
) -> Result<LiveMergeState> {
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let n_arg = format!("n={pr_number}");
    read_merge_state_with(
        |q: &'static str| {
            let query = format!("query={q}");
            let (owner_arg, repo_arg, n_arg) = (owner_arg.clone(), repo_arg.clone(), n_arg.clone());
            async move {
                github::run_gh(
                    host,
                    &[
                        "api", "graphql", "-f", &query, "-f", &owner_arg, "-f", &repo_arg, "-F",
                        &n_arg,
                    ],
                )
                .await
            }
        },
        Duration::from_secs(2),
        attempts,
    )
    .await
}

/// Decide whether GitHub's `mergeStateStatus` allows a direct merge. Returns
/// the reason to hold off, if any. `CLEAN` and `HAS_HOOKS` pass. `BLOCKED`
/// passes only when the base branch has a merge queue, since GitHub reports
/// that status for a queue-only branch; the enqueue path is then taken and
/// GitHub still enforces its rules on the queue entry. Anything else (`BEHIND`,
/// `DIRTY`, `UNSTABLE`, `DRAFT`, `UNKNOWN`) holds the merge, and the caller
/// retries while the head is unchanged (a `BLOCKED` PR only once
/// [`merge_still_blocked`] sees a change).
pub(super) fn merge_state_failure(state: &LiveMergeState) -> Option<String> {
    match state.status.as_str() {
        "CLEAN" | "HAS_HOOKS" => None,
        "BLOCKED" if state.merge_queue => None,
        "BLOCKED" => Some(
            "GitHub reports mergeStateStatus BLOCKED (a branch protection or ruleset \
             requirement is unmet)"
                .to_string(),
        ),
        other => Some(format!("GitHub reports mergeStateStatus {other}")),
    }
}

pub(super) async fn direct_merge(
    host: &str,
    repo_full: &str,
    pr_number: &str,
    head_sha: &str,
    pr_id: Option<&str>,
) -> Result<MergeOutcome> {
    let endpoint = format!("repos/{repo_full}/pulls/{pr_number}/merge");
    let sha_field = format!("sha={head_sha}");
    match github::run_gh(
        host,
        &[
            "api",
            "-X",
            "PUT",
            &endpoint,
            "-f",
            "merge_method=squash",
            "-f",
            &sha_field,
        ],
    )
    .await
    {
        Ok(_) => Ok(MergeOutcome::Merged),
        Err(e) if is_merge_queue_required(&format!("{e:#}")) => {
            enqueue_pr(host, repo_full, pr_number, head_sha, pr_id).await?;
            Ok(MergeOutcome::Queued)
        }
        Err(e) => Err(e.context(format!("Failed to merge PR #{pr_number}"))),
    }
}

/// True if a merge error says the branch only accepts merges via a queue.
pub(super) fn is_merge_queue_required(error: &str) -> bool {
    error.contains("(HTTP 405)") && error.to_ascii_lowercase().contains("merge queue")
}

/// GraphQL mutation adding a PR to the merge queue, pinned to its head.
pub(super) const ENQUEUE_MUTATION: &str = "mutation($id: ID!, $oid: GitObjectID!) { \
     enqueuePullRequest(input: {pullRequestId: $id, expectedHeadOid: $oid}) { \
     mergeQueueEntry { id } } }";

pub(super) async fn enqueue_pr(
    host: &str,
    repo_full: &str,
    pr_number: &str,
    head_sha: &str,
    pr_id: Option<&str>,
) -> Result<()> {
    // `fetch_pr_gate` supplies the node ID over GraphQL; look it up over REST
    // only when the gate came from the REST fallback.
    let node_id = match pr_id {
        Some(id) => id.to_string(),
        None => {
            // Fail-fast: a retrying lookup (waiting out a core pause) would
            // delay the enqueue past `merge_pr`'s final validation.
            github::run_gh(
                host,
                &[
                    "api",
                    &format!("repos/{repo_full}/pulls/{pr_number}"),
                    "--jq",
                    ".node_id",
                ],
            )
            .await
            .context("Failed to look up PR node ID")?
        }
    };
    let query = format!("query={ENQUEUE_MUTATION}");
    let id = format!("id={}", node_id.trim());
    let oid = format!("oid={head_sha}");
    // Single attempt: see `apply_merge_cancellations`.
    match github::run_gh(
        host,
        &["api", "graphql", "-f", &query, "-f", &id, "-f", &oid],
    )
    .await
    {
        Ok(_) => Ok(()),
        // A retry after an earlier enqueue (whose result we didn't see)
        // lands here. Already queued at the pinned head is success, not a
        // reason to keep retrying.
        Err(e) if is_already_queued(&format!("{e:#}")) => {
            log::info!("PR #{pr_number} is already in the merge queue");
            Ok(())
        }
        Err(e) => Err(e.context(format!("Failed to add PR #{pr_number} to the merge queue"))),
    }
}

/// True if a cancel mutation's error says there is nothing left to cancel
/// (e.g. a retry after a timed-out call that was in fact applied).
pub(super) fn is_already_cancelled(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("not in a merge queue")
        || e.contains("not in the merge queue")
        || e.contains("not enqueued")
        || e.contains("not queued")
        || e.contains("auto-merge is not enabled")
        || e.contains("auto merge is not enabled")
        || e.contains("not enabled for auto")
}

/// True if an enqueue error says the PR is already in the merge queue.
pub(super) fn is_already_queued(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("already") && (e.contains("merge queue") || e.contains("queued"))
}
