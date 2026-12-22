//! Unified deterministic merge-readiness check for GitHub PRs.
//!
//! Replaces the previous dead-code implementation and the inline
//! `evaluate_merge_readiness` in `pr_monitor.rs` with a single source of truth.
//!
//! **Deterministic checks (all must pass):**
//! 1. Not draft — fast bail-out
//! 2. CI passing — Check Runs API + Combined Status API (legacy)
//! 3. Review approved — last-state-per-reviewer, DISMISSED clears prior state
//! 4. No merge conflicts — `mergeable` field from GitHub API

use crate::check_source::{self, CheckResult, CheckSource};
use crate::feedback_trust::{Author, Feedback, FeedbackFilter};
use crate::github;
use crate::github::ReviewUser;
use crate::github::DEFAULT_MAX_RETRIES;
use crate::graphql;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::fmt;

/// Result of a deterministic merge-readiness check for a PR.
///
/// Each field represents one prerequisite for merging. The PR is ready
/// to merge only when all fields are `true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeReadiness {
    /// PR is not a draft.
    pub(crate) not_draft: bool,
    /// All CI check runs passed (success, skipped, or neutral), none pending/in-progress.
    pub(crate) ci_passing: bool,
    /// Review gate satisfied: at least one APPROVED review with no outstanding
    /// CHANGES_REQUESTED, or the PR author left a self-review comment (GitHub prevents
    /// self-approval) and no reviewer has blocked.
    pub(crate) review_approved: bool,
    /// No merge conflicts. `false` when GitHub's `mergeable` is `Some(false)` or `None`.
    pub(crate) no_conflicts: bool,
}

impl MergeReadiness {
    /// Returns `true` if all merge prerequisites are satisfied.
    pub(crate) fn is_ready(&self) -> bool {
        self.not_draft && self.ci_passing && self.review_approved && self.no_conflicts
    }

    /// Returns human-readable reasons for any failing checks.
    pub(crate) fn failure_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if !self.not_draft {
            reasons.push("PR is still a draft".to_string());
        }
        if !self.ci_passing {
            reasons.push("CI checks not passing".to_string());
        }
        if !self.review_approved {
            reasons.push("No approving review or outstanding changes requested".to_string());
        }
        if !self.no_conflicts {
            reasons.push("Merge conflicts or mergeability unknown".to_string());
        }
        reasons
    }
}

impl fmt::Display for MergeReadiness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let check = |ok: bool| if ok { "pass" } else { "FAIL" };
        write!(
            f,
            "draft={} ci={} reviews={} conflicts={}",
            check(self.not_draft),
            check(self.ci_passing),
            check(self.review_approved),
            check(self.no_conflicts),
        )
    }
}

/// Pre-fetched data from a poll cycle to avoid duplicate API calls.
///
/// When `poll_once()` has already fetched PR details, reviews, and check runs,
/// it can pass them here so `check_merge_readiness` doesn't re-fetch them.
#[derive(Debug)]
pub(crate) struct PreFetchedData {
    /// PR metadata: head SHA, draft status, mergeable, author login.
    pub pr: PreFetchedPr,
    /// Reviews by trusted authors, with state info for merge-readiness evaluation.
    pub reviews: Vec<ReviewApiResponse>,
    /// Check run results (conclusion + status) from the Check Runs API.
    pub check_runs: Vec<PreFetchedCheckRun>,
}

/// Pre-fetched PR metadata from a poll cycle.
#[derive(Debug)]
pub(crate) struct PreFetchedPr {
    pub head_sha: String,
    pub draft: bool,
    pub mergeable: Option<bool>,
    pub author_login: String,
}

/// Pre-fetched check run data, converted from `ci::CheckRun`.
///
/// Conclusion and status are stored as raw strings to match the format
/// expected by `evaluate_ci`. Note: `ci::CheckConclusion::Unknown` maps
/// to `Some("unknown")` here, which `evaluate_ci` correctly rejects.
#[derive(Debug)]
pub(crate) struct PreFetchedCheckRun {
    pub conclusion: Option<String>,
    pub status: Option<String>,
}

/// Check whether a PR is ready to merge by querying GitHub API.
///
/// This is a pure query function — it reads GitHub state and returns a
/// deterministic result. Same API state always produces the same output.
///
/// Prefers a single GraphQL query that bundles PR metadata, reviews, check
/// runs, legacy status contexts, and labels into one round-trip. Falls back
/// to the multi-call REST path when GraphQL is unavailable (e.g., disabled
/// on GHES) or when paginated sub-collections overflow the query limits.
pub(crate) async fn check_merge_readiness(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<MergeReadiness> {
    Ok(
        check_merge_readiness_with_head(host, owner, repo, pr_number)
            .await?
            .readiness,
    )
}

/// Merge readiness together with the head SHA it was evaluated against.
#[derive(Debug, Clone)]
pub(crate) struct ReadinessAtHead {
    pub(crate) readiness: MergeReadiness,
    pub(crate) head_sha: String,
}

/// Like [`check_merge_readiness`], but also returns the head SHA the
/// readiness was evaluated against (the data may be briefly cached), so
/// callers can confirm it matches the commit they are about to merge.
pub(crate) async fn check_merge_readiness_with_head(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<ReadinessAtHead> {
    readiness_with_head(host, owner, repo, pr_number, true).await
}

/// Like [`check_merge_readiness_with_head`], but bypasses the `gh` response
/// cache. Use right before merging, so CI that just failed or an approval
/// that was just withdrawn can't pass on a stale answer.
pub(crate) async fn check_merge_readiness_live(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<ReadinessAtHead> {
    readiness_with_head(host, owner, repo, pr_number, false).await
}

async fn readiness_with_head(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    cache: bool,
) -> Result<ReadinessAtHead> {
    match graphql::fetch_pr_merge_data(host, owner, repo, pr_number, cache).await {
        Ok(graphql::FetchOutcome::Available(data)) if !data.has_more_pages => {
            let filter = FeedbackFilter::load(host, owner, repo, &pr_number.to_string());
            return Ok(ReadinessAtHead {
                readiness: evaluate_graphql_data(&data, &filter),
                head_sha: data.head_sha.clone(),
            });
        }
        Ok(graphql::FetchOutcome::Available(_)) => {
            log::info!(
                "GraphQL result for {}/{} PR #{} has additional pages; falling back to REST for completeness",
                owner,
                repo,
                pr_number
            );
        }
        Ok(graphql::FetchOutcome::Unavailable) => {
            // is_graphql_unavailable already logged at info level
        }
        Err(e) => {
            log::warn!(
                "GraphQL merge-readiness fetch failed for {}/{} PR #{}: {:#}. Falling back to REST.",
                owner,
                repo,
                pr_number,
                e
            );
        }
    }

    check_merge_readiness_rest(host, owner, repo, pr_number, cache).await
}

/// REST-based merge readiness check. Used as a fallback when GraphQL is
/// unavailable.
async fn check_merge_readiness_rest(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    cache: bool,
) -> Result<ReadinessAtHead> {
    let pr_str = pr_number.to_string();

    // Fetch PR details (for draft, mergeable, head SHA) and reviews concurrently
    let (pr, reviews) = tokio::try_join!(
        get_pr_details(host, owner, repo, &pr_str, cache),
        get_reviews(host, owner, repo, &pr_str, cache),
    )?;

    // Fast bail-out: draft PRs are never ready
    if pr.draft {
        return Ok(ReadinessAtHead {
            readiness: MergeReadiness {
                not_draft: false,
                ci_passing: false,
                review_approved: false,
                no_conflicts: false,
            },
            head_sha: pr.head_sha,
        });
    }

    // Sequential: needs head SHA from get_pr_details above
    let (check_runs, combined_status) = tokio::try_join!(
        get_check_runs(host, owner, repo, &pr.head_sha, cache),
        get_combined_status(host, owner, repo, &pr.head_sha, cache),
    )?;

    let ci_passing = evaluate_ci(&check_runs) && evaluate_combined_status(&combined_status);
    let review_approved = evaluate_reviews(&reviews, &pr.author_login);
    let no_conflicts = pr.mergeable == Some(true);

    Ok(ReadinessAtHead {
        readiness: MergeReadiness {
            not_draft: true,
            ci_passing,
            review_approved,
            no_conflicts,
        },
        head_sha: pr.head_sha,
    })
}

/// Check merge readiness using pre-fetched poll cycle data.
///
/// Skips the PR details, reviews, and check runs API calls since `poll_once()`
/// already fetched them. Only fetches the combined status (legacy Statuses API),
/// which is unique to merge-readiness and not needed by the poll loop.
pub(crate) async fn check_merge_readiness_with_data(
    host: &str,
    owner: &str,
    repo: &str,
    data: &PreFetchedData,
) -> Result<MergeReadiness> {
    // Fast bail-out: draft PRs are never ready
    if data.pr.draft {
        return Ok(MergeReadiness {
            not_draft: false,
            ci_passing: false,
            review_approved: false,
            no_conflicts: false,
        });
    }

    // Only fetch combined status (legacy Statuses API) — not fetched by poll_once.
    let combined_status = get_combined_status(host, owner, repo, &data.pr.head_sha, true).await?;

    // Convert pre-fetched check runs to internal format for evaluate_ci
    let check_runs: Vec<CheckRun> = data
        .check_runs
        .iter()
        .map(|cr| CheckRun {
            conclusion: cr.conclusion.clone(),
            status: cr.status.clone(),
        })
        .collect();

    let ci_passing = evaluate_ci(&check_runs) && evaluate_combined_status(&combined_status);
    let review_approved = evaluate_reviews(&data.reviews, &data.pr.author_login);
    let no_conflicts = data.pr.mergeable == Some(true);

    Ok(MergeReadiness {
        not_draft: true,
        ci_passing,
        review_approved,
        no_conflicts,
    })
}

// --- Internal types ---

#[derive(Debug)]
struct PrDetails {
    head_sha: String,
    draft: bool,
    /// `None` means GitHub hasn't computed mergeability yet.
    mergeable: Option<bool>,
    /// Login of the PR author.
    author_login: String,
}

#[derive(Debug, Deserialize)]
struct PrApiResponse {
    head: HeadRef,
    mergeable: Option<bool>,
    #[serde(default)]
    draft: bool,
    user: PrUser,
}

#[derive(Debug, Deserialize)]
struct PrUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct HeadRef {
    sha: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReviewApiResponse {
    pub(crate) state: String,
    pub(crate) user: ReviewUser,
}

#[derive(Debug, Deserialize)]
struct CheckRun {
    conclusion: Option<String>,
    status: Option<String>,
}

impl CheckResult for CheckRun {
    fn is_skipped(&self) -> bool {
        self.conclusion.as_deref() == Some("skipped")
    }

    fn is_cancelled(&self) -> bool {
        self.conclusion.as_deref() == Some("cancelled")
    }
}

/// Combined commit status from the legacy Statuses API.
#[derive(Debug, Deserialize)]
struct CombinedStatus {
    /// One of: success, pending, failure, error
    state: String,
    total_count: u64,
}

// --- API helpers ---

/// Wrapper around the shared retry helper that bails on non-success output.
///
/// merge_readiness callers expect the function to return `Err` on API failure
/// (not just a non-zero exit status), so this wrapper adds the bail check.
async fn gh_api_with_retry(
    host: &str,
    args: &[&str],
    max_retries: u32,
) -> Result<std::process::Output> {
    let output = github::gh_api_with_retry(host, args, max_retries).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let args_str = args.join(" ");
        anyhow::bail!(
            "GitHub API call failed: gh {} — {}",
            args_str,
            stderr.trim()
        );
    }
    Ok(output)
}

// --- Data fetching ---

/// `gh` flags for the short response cache. Omitted for live checks, e.g.
/// the final gate right before a merge, where a 20s-old answer could miss a
/// CI failure or a withdrawn approval.
pub(crate) fn cache_flags(cache: bool) -> &'static [&'static str] {
    if cache {
        &["--cache", "20s"]
    } else {
        &[]
    }
}

async fn get_pr_details(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    cache: bool,
) -> Result<PrDetails> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/pulls/{pr_number}");
    let mut args = vec!["api", endpoint.as_str()];
    args.extend(cache_flags(cache));
    let output = gh_api_with_retry(host, &args, DEFAULT_MAX_RETRIES).await?;

    let pr: PrApiResponse =
        serde_json::from_slice(&output.stdout).context("Failed to parse PR JSON")?;

    Ok(PrDetails {
        head_sha: pr.head.sha,
        draft: pr.draft,
        mergeable: pr.mergeable,
        author_login: pr.user.login,
    })
}

/// The reviews by trusted authors.
async fn get_reviews(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: &str,
    cache: bool,
) -> Result<Vec<ReviewApiResponse>> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/pulls/{pr_number}/reviews");
    // --paginate with --jq '.[]' streams one JSON object per line across pages
    let mut args = vec!["api", endpoint.as_str(), "--paginate", "--jq", ".[]"];
    args.extend(cache_flags(cache));
    let output = gh_api_with_retry(host, &args, DEFAULT_MAX_RETRIES).await?;

    let stdout =
        std::str::from_utf8(&output.stdout).context("Failed to decode reviews stdout as UTF-8")?;

    let filter = FeedbackFilter::load(host, owner, repo, pr_number);
    parse_trusted_reviews(stdout, &filter)
}

/// Reads one review per line, and leaves out those `filter` turns down.
fn parse_trusted_reviews(stdout: &str, filter: &FeedbackFilter) -> Result<Vec<ReviewApiResponse>> {
    let mut reviews = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let review: serde_json::Value =
            serde_json::from_str(line).context("Failed to parse review JSON line")?;
        let id = review["id"].to_string();
        if !filter.accepts(Feedback::Review, &id, Author::from_rest(&review)) {
            continue;
        }
        let review = serde_json::from_value(review).context("Failed to parse review")?;
        reviews.push(review);
    }

    Ok(reviews)
}

/// Fetch check runs for a commit, without superseded ones.
async fn get_check_runs(
    host: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    cache: bool,
) -> Result<Vec<CheckRun>> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/commits/{sha}/check-runs");
    // --paginate with --jq streams individual check run objects, one per line
    let mut args = vec![
        "api",
        endpoint.as_str(),
        "--paginate",
        "--jq",
        ".check_runs[]",
    ];
    args.extend(cache_flags(cache));
    let output = gh_api_with_retry(host, &args, DEFAULT_MAX_RETRIES).await?;

    let stdout = std::str::from_utf8(&output.stdout)
        .context("Failed to decode check runs stdout as UTF-8")?;

    let mut check_runs = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let source: CheckSource =
            serde_json::from_str(line).context("Failed to parse check run JSON line")?;
        let check_run: CheckRun =
            serde_json::from_str(line).context("Failed to parse check run JSON line")?;
        check_runs.push((source, check_run));
    }

    check_source::latest_rest(host, &repo_full, sha, check_runs).await
}

/// Fetch the combined commit status (legacy Statuses API) for a given SHA.
async fn get_combined_status(
    host: &str,
    owner: &str,
    repo: &str,
    sha: &str,
    cache: bool,
) -> Result<CombinedStatus> {
    let repo_full = github::repo_slug(owner, repo);
    let endpoint = format!("repos/{repo_full}/commits/{sha}/status");
    let mut args = vec!["api", endpoint.as_str()];
    args.extend(cache_flags(cache));
    let output = gh_api_with_retry(host, &args, DEFAULT_MAX_RETRIES).await?;

    let status: CombinedStatus =
        serde_json::from_slice(&output.stdout).context("Failed to parse combined status JSON")?;

    Ok(status)
}

/// Evaluate merge readiness from a fully-populated GraphQL response.
///
/// Mirrors the REST path's logic so results are identical for the same
/// underlying GitHub state. Legacy status contexts from the rollup are
/// treated like the combined-status API: the gate passes when every context
/// is in the `success` state, or when there are no contexts at all.
///
/// Reviews by authors `filter` turns down don't count, neither for nor against.
pub(crate) fn evaluate_graphql_data(
    data: &graphql::MergeReadinessData,
    filter: &FeedbackFilter,
) -> MergeReadiness {
    if data.draft {
        return MergeReadiness {
            not_draft: false,
            ci_passing: false,
            review_approved: false,
            no_conflicts: false,
        };
    }

    let check_runs: Vec<CheckRun> = data
        .check_runs
        .iter()
        .map(|cr| CheckRun {
            conclusion: cr.conclusion.clone(),
            status: cr.status.clone(),
        })
        .collect();

    let reviews: Vec<ReviewApiResponse> = data
        .reviews
        .iter()
        .filter(|r| {
            let id = r.id.as_deref().unwrap_or("(unknown ID)");
            filter.accepts(Feedback::Review, id, r.author())
        })
        .map(|r| ReviewApiResponse {
            state: r.state.clone(),
            user: ReviewUser {
                login: r.author_login.clone(),
            },
        })
        .collect();

    // Prefer the rollup's top-level aggregate state when available: it is not
    // paginated, so it remains accurate even when `contexts` exceeds our page
    // size. Fall back to per-StatusContext aggregation (matching the REST
    // `evaluate_combined_status` behavior of treating zero legacy statuses as
    // passing) when the rollup is null (no CI wired up on the head commit).
    let legacy_statuses_ok = match data.rollup_state.as_deref() {
        Some(state) => state == "success",
        None => data.status_contexts.iter().all(|sc| sc.state == "success"),
    };

    let ci_passing = evaluate_ci(&check_runs) && legacy_statuses_ok;
    let review_approved = evaluate_reviews(&reviews, &data.author_login);
    let no_conflicts = data.mergeable == Some(true);

    MergeReadiness {
        not_draft: true,
        ci_passing,
        review_approved,
        no_conflicts,
    }
}

// --- Evaluation logic (pure functions, easy to test) ---

/// Check Runs API: passes when every check run is complete with `success`, `skipped`, or `neutral`.
/// `neutral` is treated as passing to match GitHub branch protection behavior.
/// Any pending/in-progress run or a failing conclusion means CI is not passing.
/// Returns `true` when no check runs exist (repo may use only legacy statuses or no CI).
fn evaluate_ci(check_runs: &[CheckRun]) -> bool {
    if check_runs.is_empty() {
        return true;
    }

    check_runs.iter().all(|cr| {
        if cr.status.as_deref() != Some("completed") {
            return false;
        }
        matches!(
            cr.conclusion.as_deref(),
            Some("success") | Some("skipped") | Some("neutral")
        )
    })
}

/// Legacy Statuses API: passes when the combined state is `success`, or when
/// no statuses exist (total_count == 0). Repos using only Check Runs will have
/// total_count == 0 here, which is fine since `evaluate_ci` covers those.
fn evaluate_combined_status(status: &CombinedStatus) -> bool {
    if status.total_count == 0 {
        return true;
    }
    status.state == "success"
}

/// Reviews pass when there is at least one APPROVED review and no outstanding
/// CHANGES_REQUESTED from any reviewer. A reviewer who first requested changes
/// then later approved is considered approved (last state per reviewer wins).
///
/// DISMISSED reviews clear the reviewer's prior state entirely, fixing a bug
/// where a dismissed CHANGES_REQUESTED would still block.
///
/// **Self-review exception:** GitHub prevents users from approving their own PRs,
/// so self-reviews can only produce COMMENTED state. When the PR author has left
/// a COMMENTED review (self-review) and no other reviewer has blocked, the review
/// gate is satisfied. This allows autonomous minions to pass the merge-readiness
/// check without requiring an external reviewer.
fn evaluate_reviews(reviews: &[ReviewApiResponse], pr_author: &str) -> bool {
    use std::collections::HashMap;

    // Build per-reviewer last-state map (reviews come chronologically from API)
    let mut reviewer_state: HashMap<&str, &str> = HashMap::new();
    let mut author_commented = false;

    for review in reviews {
        let state = review.state.as_str();
        match state {
            "APPROVED" | "CHANGES_REQUESTED" => {
                reviewer_state.insert(&review.user.login, state);
            }
            "DISMISSED" => {
                // DISMISSED clears the reviewer's prior state
                reviewer_state.remove(review.user.login.as_str());
                if review.user.login == pr_author {
                    author_commented = false;
                }
            }
            "COMMENTED" if review.user.login == pr_author => {
                author_commented = true;
            }
            _ => {
                // PENDING — don't change approval state
            }
        }
    }

    let has_approval = reviewer_state.values().any(|&s| s == "APPROVED");
    let has_blocking = reviewer_state.values().any(|&s| s == "CHANGES_REQUESTED");

    if has_blocking {
        return false;
    }

    // Standard path: at least one external APPROVED review
    if has_approval {
        return true;
    }

    // Self-review exception: the author left a COMMENTED review (GitHub prevents
    // self-approval) and no other reviewer has blocked.
    author_commented
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feedback_trust::test_support::default_filter;

    // --- evaluate_ci tests ---

    #[test]
    fn test_ci_all_success() {
        let runs = vec![
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
        ];
        assert!(evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_skipped() {
        let runs = vec![
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("skipped".into()),
                status: Some("completed".into()),
            },
        ];
        assert!(evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_neutral_passing() {
        // neutral is treated as passing (matches GitHub branch protection)
        let runs = vec![
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("neutral".into()),
                status: Some("completed".into()),
            },
        ];
        assert!(evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_failure() {
        let runs = vec![
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("failure".into()),
                status: Some("completed".into()),
            },
        ];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_cancelled() {
        let runs = vec![CheckRun {
            conclusion: Some("cancelled".into()),
            status: Some("completed".into()),
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_timed_out() {
        let runs = vec![CheckRun {
            conclusion: Some("timed_out".into()),
            status: Some("completed".into()),
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_with_action_required() {
        let runs = vec![CheckRun {
            conclusion: Some("action_required".into()),
            status: Some("completed".into()),
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_pending_run() {
        let runs = vec![CheckRun {
            conclusion: None,
            status: Some("in_progress".into()),
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_queued_run() {
        let runs = vec![CheckRun {
            conclusion: None,
            status: Some("queued".into()),
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_no_status_no_conclusion() {
        let runs = vec![CheckRun {
            conclusion: None,
            status: None,
        }];
        assert!(!evaluate_ci(&runs));
    }

    #[test]
    fn test_ci_no_checks() {
        assert!(evaluate_ci(&[]));
    }

    // --- evaluate_combined_status tests ---

    #[test]
    fn test_combined_status_success() {
        let status = CombinedStatus {
            state: "success".into(),
            total_count: 2,
        };
        assert!(evaluate_combined_status(&status));
    }

    #[test]
    fn test_combined_status_pending() {
        let status = CombinedStatus {
            state: "pending".into(),
            total_count: 1,
        };
        assert!(!evaluate_combined_status(&status));
    }

    #[test]
    fn test_combined_status_failure() {
        let status = CombinedStatus {
            state: "failure".into(),
            total_count: 3,
        };
        assert!(!evaluate_combined_status(&status));
    }

    #[test]
    fn test_combined_status_error() {
        let status = CombinedStatus {
            state: "error".into(),
            total_count: 1,
        };
        assert!(!evaluate_combined_status(&status));
    }

    #[test]
    fn test_combined_status_no_statuses() {
        let status = CombinedStatus {
            state: "pending".into(),
            total_count: 0,
        };
        assert!(evaluate_combined_status(&status));
    }

    // --- evaluate_reviews tests ---

    #[test]
    fn test_reviews_single_approval() {
        let reviews = vec![ReviewApiResponse {
            state: "APPROVED".into(),
            user: ReviewUser {
                login: "alice".into(),
            },
        }];
        assert!(evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_no_reviews() {
        assert!(!evaluate_reviews(&[], "author"));
    }

    #[test]
    fn test_reviews_only_comments() {
        let reviews = vec![ReviewApiResponse {
            state: "COMMENTED".into(),
            user: ReviewUser {
                login: "alice".into(),
            },
        }];
        assert!(!evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_changes_requested() {
        let reviews = vec![ReviewApiResponse {
            state: "CHANGES_REQUESTED".into(),
            user: ReviewUser {
                login: "alice".into(),
            },
        }];
        assert!(!evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_approved_then_changes_requested_by_different_reviewer() {
        let reviews = vec![
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
        ];
        assert!(!evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_changes_requested_then_approved_same_reviewer() {
        let reviews = vec![
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_approved_by_one_changes_by_another_then_other_approves() {
        let reviews = vec![
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_dismissed_clears_prior_state() {
        // DISMISSED should clear the reviewer's prior CHANGES_REQUESTED
        let reviews = vec![
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "DISMISSED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
        ];
        // Bob's CHANGES_REQUESTED was dismissed, Alice approved → ready
        assert!(evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_dismissed_alone_not_sufficient() {
        // DISMISSED alone doesn't count as approval
        let reviews = vec![ReviewApiResponse {
            state: "DISMISSED".into(),
            user: ReviewUser {
                login: "alice".into(),
            },
        }];
        assert!(!evaluate_reviews(&reviews, "author"));
    }

    #[test]
    fn test_reviews_pending_ignored() {
        let reviews = vec![
            ReviewApiResponse {
                state: "PENDING".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "bob".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "author"));
    }

    // --- Self-review tests ---

    #[test]
    fn test_reviews_self_review_comment_satisfies_gate() {
        // PR author left a COMMENTED review (self-review). GitHub prevents
        // self-approval, so COMMENTED is the best the author can do.
        let reviews = vec![ReviewApiResponse {
            state: "COMMENTED".into(),
            user: ReviewUser {
                login: "minion-bot".into(),
            },
        }];
        assert!(evaluate_reviews(&reviews, "minion-bot"));
    }

    #[test]
    fn test_reviews_self_review_comment_blocked_by_changes_requested() {
        // Author self-reviewed, but another reviewer requested changes — blocked.
        let reviews = vec![
            ReviewApiResponse {
                state: "COMMENTED".into(),
                user: ReviewUser {
                    login: "minion-bot".into(),
                },
            },
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
        ];
        assert!(!evaluate_reviews(&reviews, "minion-bot"));
    }

    #[test]
    fn test_reviews_non_author_comment_does_not_satisfy_gate() {
        // COMMENTED review from someone other than the author should NOT satisfy gate.
        let reviews = vec![ReviewApiResponse {
            state: "COMMENTED".into(),
            user: ReviewUser {
                login: "alice".into(),
            },
        }];
        assert!(!evaluate_reviews(&reviews, "minion-bot"));
    }

    #[test]
    fn test_reviews_self_review_with_external_approval() {
        // Both self-review and external approval — should pass.
        let reviews = vec![
            ReviewApiResponse {
                state: "COMMENTED".into(),
                user: ReviewUser {
                    login: "minion-bot".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "minion-bot"));
    }

    #[test]
    fn test_reviews_self_review_after_external_approval_dismissed() {
        // External approval was dismissed; only author self-comment remains.
        let reviews = vec![
            ReviewApiResponse {
                state: "COMMENTED".into(),
                user: ReviewUser {
                    login: "minion-bot".into(),
                },
            },
            ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "DISMISSED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "minion-bot"));
    }

    #[test]
    fn test_reviews_self_review_after_blocker_dismissed() {
        // Blocker dismissed, then author self-reviews — should pass.
        let reviews = vec![
            ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "DISMISSED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            },
            ReviewApiResponse {
                state: "COMMENTED".into(),
                user: ReviewUser {
                    login: "minion-bot".into(),
                },
            },
        ];
        assert!(evaluate_reviews(&reviews, "minion-bot"));
    }

    // --- MergeReadiness tests ---

    #[test]
    fn test_merge_readiness_all_passing() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: true,
            review_approved: true,
            no_conflicts: true,
        };
        assert!(mr.is_ready());
    }

    #[test]
    fn test_merge_readiness_draft() {
        let mr = MergeReadiness {
            not_draft: false,
            ci_passing: true,
            review_approved: true,
            no_conflicts: true,
        };
        assert!(!mr.is_ready());
    }

    #[test]
    fn test_merge_readiness_ci_failing() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: false,
            review_approved: true,
            no_conflicts: true,
        };
        assert!(!mr.is_ready());
    }

    #[test]
    fn test_merge_readiness_not_approved() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: true,
            review_approved: false,
            no_conflicts: true,
        };
        assert!(!mr.is_ready());
    }

    #[test]
    fn test_merge_readiness_has_conflicts() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: true,
            review_approved: true,
            no_conflicts: false,
        };
        assert!(!mr.is_ready());
    }

    #[test]
    fn test_merge_readiness_display() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: true,
            review_approved: false,
            no_conflicts: true,
        };
        let s = mr.to_string();
        assert!(s.contains("ci=pass"));
        assert!(s.contains("reviews=FAIL"));
        assert!(s.contains("conflicts=pass"));
        assert!(s.contains("draft=pass"));
    }

    #[test]
    fn test_merge_readiness_all_failing_display() {
        let mr = MergeReadiness {
            not_draft: false,
            ci_passing: false,
            review_approved: false,
            no_conflicts: false,
        };
        assert!(!mr.is_ready());
        let s = mr.to_string();
        assert!(s.contains("draft=FAIL"));
        assert!(s.contains("ci=FAIL"));
        assert!(s.contains("reviews=FAIL"));
        assert!(s.contains("conflicts=FAIL"));
    }

    #[test]
    fn test_merge_readiness_failure_reasons() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: false,
            review_approved: true,
            no_conflicts: false,
        };
        let reasons = mr.failure_reasons();
        assert_eq!(reasons.len(), 2);
        assert!(reasons.iter().any(|r| r.contains("CI")));
        assert!(reasons.iter().any(|r| r.contains("conflicts")));
    }

    #[test]
    fn test_merge_readiness_no_failure_reasons_when_ready() {
        let mr = MergeReadiness {
            not_draft: true,
            ci_passing: true,
            review_approved: true,
            no_conflicts: true,
        };
        assert!(mr.failure_reasons().is_empty());
    }

    // --- mergeable field edge cases ---

    #[test]
    fn test_mergeable_null_treated_as_not_ready() {
        let pr = PrDetails {
            head_sha: "abc123".into(),
            draft: false,
            mergeable: None,
            author_login: "author".into(),
        };
        assert!(pr.mergeable != Some(true));
    }

    #[test]
    fn test_mergeable_false_treated_as_not_ready() {
        let pr = PrDetails {
            head_sha: "abc123".into(),
            draft: false,
            mergeable: Some(false),
            author_login: "author".into(),
        };
        assert!(pr.mergeable != Some(true));
    }

    #[test]
    fn test_mergeable_true_is_ready() {
        let pr = PrDetails {
            head_sha: "abc123".into(),
            draft: false,
            mergeable: Some(true),
            author_login: "author".into(),
        };
        assert!(pr.mergeable == Some(true));
    }

    // NOTE: Tests for `crate::github::is_retryable_error` are co-located with
    // the function definition in `src/github.rs` (see the `test_is_retryable_error_*`
    // cases there). We intentionally do not duplicate those tests here.

    // --- PreFetchedData evaluation tests ---
    // These tests verify that check_merge_readiness_with_data produces identical
    // results to the evaluation logic in check_merge_readiness, ensuring the
    // pre-fetched data path doesn't change behavior.

    /// Helper to evaluate merge readiness from pre-fetched data synchronously
    /// (skips the combined_status API call by testing the pure evaluation functions).
    ///
    /// NOTE: This mirrors the logic in `check_merge_readiness_with_data` minus the
    /// async `get_combined_status` call. If that function's evaluation logic changes,
    /// update this helper to match.
    fn evaluate_from_prefetched(data: &PreFetchedData) -> MergeReadiness {
        if data.pr.draft {
            return MergeReadiness {
                not_draft: false,
                ci_passing: false,
                review_approved: false,
                no_conflicts: false,
            };
        }

        let check_runs: Vec<CheckRun> = data
            .check_runs
            .iter()
            .map(|cr| CheckRun {
                conclusion: cr.conclusion.clone(),
                status: cr.status.clone(),
            })
            .collect();

        let ci_passing = evaluate_ci(&check_runs);
        let review_approved = evaluate_reviews(&data.reviews, &data.pr.author_login);
        let no_conflicts = data.pr.mergeable == Some(true);

        MergeReadiness {
            not_draft: true,
            ci_passing,
            review_approved,
            no_conflicts,
        }
    }

    #[test]
    fn test_prefetched_all_passing() {
        let data = PreFetchedData {
            pr: PreFetchedPr {
                head_sha: "abc123".into(),
                draft: false,
                mergeable: Some(true),
                author_login: "bot".into(),
            },
            reviews: vec![ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            }],
            check_runs: vec![PreFetchedCheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            }],
        };

        let readiness = evaluate_from_prefetched(&data);
        assert!(readiness.is_ready());
    }

    #[test]
    fn test_prefetched_draft_pr() {
        let data = PreFetchedData {
            pr: PreFetchedPr {
                head_sha: "abc123".into(),
                draft: true,
                mergeable: Some(true),
                author_login: "bot".into(),
            },
            reviews: vec![],
            check_runs: vec![],
        };

        let readiness = evaluate_from_prefetched(&data);
        assert!(!readiness.is_ready());
        assert!(!readiness.not_draft);
    }

    #[test]
    fn test_prefetched_ci_failure() {
        let data = PreFetchedData {
            pr: PreFetchedPr {
                head_sha: "abc123".into(),
                draft: false,
                mergeable: Some(true),
                author_login: "bot".into(),
            },
            reviews: vec![ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            }],
            check_runs: vec![PreFetchedCheckRun {
                conclusion: Some("failure".into()),
                status: Some("completed".into()),
            }],
        };

        let readiness = evaluate_from_prefetched(&data);
        assert!(!readiness.ci_passing);
    }

    #[test]
    fn test_prefetched_review_not_approved() {
        let data = PreFetchedData {
            pr: PreFetchedPr {
                head_sha: "abc123".into(),
                draft: false,
                mergeable: Some(true),
                author_login: "bot".into(),
            },
            reviews: vec![ReviewApiResponse {
                state: "CHANGES_REQUESTED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            }],
            check_runs: vec![PreFetchedCheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            }],
        };

        let readiness = evaluate_from_prefetched(&data);
        assert!(!readiness.review_approved);
    }

    #[test]
    fn test_prefetched_merge_conflict() {
        let data = PreFetchedData {
            pr: PreFetchedPr {
                head_sha: "abc123".into(),
                draft: false,
                mergeable: Some(false),
                author_login: "bot".into(),
            },
            reviews: vec![ReviewApiResponse {
                state: "APPROVED".into(),
                user: ReviewUser {
                    login: "alice".into(),
                },
            }],
            check_runs: vec![PreFetchedCheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            }],
        };

        let readiness = evaluate_from_prefetched(&data);
        assert!(!readiness.no_conflicts);
    }

    // --- GraphQL evaluation tests ---

    fn gql_data(
        draft: bool,
        mergeable: Option<bool>,
        author: &str,
        reviews: Vec<(&str, &str)>,
        check_runs: Vec<(Option<&str>, Option<&str>)>,
        status_contexts: Vec<&str>,
    ) -> graphql::MergeReadinessData {
        graphql::MergeReadinessData {
            head_sha: "sha".into(),
            draft,
            mergeable,
            author_login: author.into(),
            reviews: reviews
                .into_iter()
                .map(|(state, login)| graphql::ReviewInfo {
                    id: None,
                    state: state.into(),
                    author_login: login.into(),
                    author_kind: Some("User".into()),
                    author_association: Some("OWNER".into()),
                })
                .collect(),
            check_runs: check_runs
                .into_iter()
                .map(|(status, conclusion)| graphql::CheckRunInfo {
                    status: status.map(Into::into),
                    conclusion: conclusion.map(Into::into),
                })
                .collect(),
            status_contexts: status_contexts
                .into_iter()
                .map(|state| graphql::StatusContextInfo {
                    state: state.into(),
                })
                .collect(),
            rollup_state: None,
            labels: vec![],
            has_more_pages: false,
        }
    }

    #[test]
    fn test_graphql_evaluate_all_passing() {
        let data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec!["success"],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(mr.is_ready());
    }

    /// An outsider can neither approve nor block, on either API.
    #[test]
    fn test_reviews_by_outsiders_do_not_count() {
        for (reviews, ready) in [
            (vec![("APPROVED", "eve", "NONE")], false),
            (vec![("APPROVED", "eve", "CONTRIBUTOR")], false),
            (vec![("APPROVED", "alice", "MEMBER")], true),
            (
                vec![
                    ("APPROVED", "alice", "MEMBER"),
                    ("CHANGES_REQUESTED", "eve", "NONE"),
                ],
                true,
            ),
            (
                vec![
                    ("APPROVED", "alice", "MEMBER"),
                    ("CHANGES_REQUESTED", "bob", "COLLABORATOR"),
                ],
                false,
            ),
        ] {
            let states = reviews.iter().map(|(state, login, _)| (*state, *login));
            let checks = vec![(Some("completed"), Some("success"))];
            let mut data = gql_data(false, Some(true), "me", states.collect(), checks, vec![]);
            for (info, (_, _, association)) in data.reviews.iter_mut().zip(&reviews) {
                info.author_association = Some(association.to_string());
            }
            let readiness = evaluate_graphql_data(&data, &default_filter());
            assert_eq!(readiness.is_ready(), ready, "GraphQL: {reviews:?}");

            let lines = reviews.iter().map(|(state, login, association)| {
                serde_json::json!({
                    "id": 1, "state": state, "author_association": association,
                    "user": {"login": login, "type": "User"},
                })
                .to_string()
            });
            let lines = lines.collect::<Vec<_>>().join("\n");
            let kept = parse_trusted_reviews(&lines, &default_filter()).unwrap();
            assert_eq!(evaluate_reviews(&kept, "me"), ready, "REST: {reviews:?}");
        }
    }

    #[test]
    fn test_graphql_evaluate_draft_bails_out() {
        let data = gql_data(true, Some(true), "bot", vec![], vec![], vec![]);
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.not_draft);
        assert!(!mr.is_ready());
    }

    #[test]
    fn test_graphql_evaluate_legacy_status_failure_blocks() {
        let data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![], // no modern check runs
            vec!["success", "pending"],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.ci_passing);
    }

    #[test]
    fn test_graphql_evaluate_no_legacy_statuses_ok() {
        // Repos using only Check Runs emit an empty status contexts list;
        // that should not block readiness.
        let data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec![],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(mr.is_ready());
    }

    #[test]
    fn test_graphql_evaluate_unknown_mergeable_blocks() {
        let data = gql_data(
            false,
            None,
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec![],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.no_conflicts);
    }

    #[test]
    fn test_graphql_evaluate_self_review_gate() {
        let data = gql_data(
            false,
            Some(true),
            "minion-bot",
            vec![("COMMENTED", "minion-bot")],
            vec![(Some("completed"), Some("success"))],
            vec![],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(mr.is_ready());
    }

    #[test]
    fn test_graphql_evaluate_rollup_state_success_takes_precedence() {
        // Rollup state is authoritative when present (not paginated), so a
        // missing StatusContext (e.g. >100 contexts) can't cause a false pass.
        let mut data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec![], // no per-context statuses visible
        );
        data.rollup_state = Some("success".into());
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(mr.is_ready());
    }

    #[test]
    fn test_graphql_evaluate_rollup_state_failure_blocks() {
        // Rollup state reports failure even though visible contexts all pass
        // (simulates a failing context not returned in the current page).
        let mut data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec!["success"],
        );
        data.rollup_state = Some("failure".into());
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.ci_passing);
    }

    #[test]
    fn test_graphql_evaluate_rollup_state_pending_blocks() {
        let mut data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("APPROVED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec![],
        );
        data.rollup_state = Some("pending".into());
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.ci_passing);
    }

    #[test]
    fn test_graphql_evaluate_changes_requested_blocks() {
        let data = gql_data(
            false,
            Some(true),
            "bot",
            vec![("CHANGES_REQUESTED", "alice")],
            vec![(Some("completed"), Some("success"))],
            vec!["success"],
        );
        let mr = evaluate_graphql_data(&data, &default_filter());
        assert!(!mr.review_approved);
    }

    #[test]
    fn test_prefetched_check_run_conversion_matches_internal() {
        // Verify that PreFetchedCheckRun → CheckRun conversion produces identical
        // evaluation results as using CheckRun directly.
        let prefetched_runs = [
            PreFetchedCheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            PreFetchedCheckRun {
                conclusion: Some("skipped".into()),
                status: Some("completed".into()),
            },
            PreFetchedCheckRun {
                conclusion: Some("neutral".into()),
                status: Some("completed".into()),
            },
        ];

        let direct_runs = vec![
            CheckRun {
                conclusion: Some("success".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("skipped".into()),
                status: Some("completed".into()),
            },
            CheckRun {
                conclusion: Some("neutral".into()),
                status: Some("completed".into()),
            },
        ];

        let converted: Vec<CheckRun> = prefetched_runs
            .iter()
            .map(|cr| CheckRun {
                conclusion: cr.conclusion.clone(),
                status: cr.status.clone(),
            })
            .collect();

        assert_eq!(evaluate_ci(&converted), evaluate_ci(&direct_runs));
    }

    #[test]
    fn test_cache_flags() {
        assert_eq!(cache_flags(true), &["--cache", "20s"]);
        assert!(cache_flags(false).is_empty());
    }
}
