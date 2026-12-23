//! GraphQL-based merge-readiness data fetching.
//!
//! Replaces 5+ REST calls with a single GraphQL query per merge-readiness
//! check. The `repository.pullRequest` query returns PR metadata, reviews,
//! check runs, legacy status contexts, and labels in one round-trip.
//!
//! GraphQL may be disabled or misconfigured on GHES installations; callers
//! are expected to fall back to REST when [`fetch_pr_merge_data`] returns
//! [`FetchOutcome::Unavailable`].

use crate::check_source::{self, check_source_fields, CheckResult, CheckSource};
use crate::feedback_trust::{gql_author_fields, Author};
use crate::github;
use crate::github::DEFAULT_MAX_RETRIES;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;

/// Sentinels substituted for null author logins. They contain `<`, which is
/// invalid in a GitHub login, so they can never collide with a real user —
/// and the per-review suffix ensures two ghost reviewers never match each
/// other or a ghost PR author.
const GHOST_PR_AUTHOR: &str = "<ghost-pr-author>";
const GHOST_REVIEW_AUTHOR_PREFIX: &str = "<ghost-review-author-";
const GHOST_COMMENT_AUTHOR_PREFIX: &str = "<ghost-comment-author-";

const QUERY: &str = concat!(
    r#"query($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      isDraft
      mergeable
      headRefOid
      author { login }
      labels(first: 50) {
        nodes { name }
        pageInfo { hasNextPage }
      }
      # Reviews are returned in ascending creation order (GitHub's default for
      # this connection — there is no orderBy argument on PullRequest.reviews).
      # `evaluate_reviews` depends on this chronological ordering so that
      # DISMISSED can correctly clear a reviewer's prior state.
      reviews(first: 100) {
        nodes {
          fullDatabaseId
          state
          "#,
    gql_author_fields!(),
    r#"
        }
        pageInfo { hasNextPage }
      }
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              state
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on CheckRun {
                    name
                    status
                    conclusion
                    "#,
    check_source_fields!(),
    r#"
                  }
                  ... on StatusContext {
                    context
                    state
                  }
                }
                pageInfo { hasNextPage }
              }
            }
          }
        }
      }
    }
  }
}"#
);

const POLL_QUERY: &str = concat!(
    r#"query($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      state
      isDraft
      mergeable
      headRefOid
      createdAt
      author { login }
      labels(first: 50) {
        nodes { name }
        pageInfo { hasNextPage }
      }
      reviews(first: 100) {
        nodes {
          fullDatabaseId
          state
          submittedAt
          body
          "#,
    gql_author_fields!(),
    r#"
        }
        pageInfo { hasNextPage }
      }
      comments(last: 100) {
        nodes {
          id
          body
          createdAt
          authorAssociation
          author {
            __typename
            login
            ... on User { name }
          }
        }
        pageInfo { hasPreviousPage }
      }
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              state
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on CheckRun {
                    name
                    status
                    conclusion
                    "#,
    check_source_fields!(),
    r#"
                  }
                  ... on StatusContext {
                    context
                    state
                  }
                }
                pageInfo { hasNextPage }
              }
            }
          }
        }
      }
    }
  }
}"#
);

/// Outcome of attempting to fetch merge-readiness data via GraphQL.
#[derive(Debug)]
pub(crate) enum FetchOutcome<T = MergeReadinessData> {
    /// GraphQL query succeeded and returned usable data.
    Available(T),
    /// GraphQL endpoint is unavailable (e.g., disabled on GHES, 404/403).
    /// Callers should fall back to REST.
    Unavailable,
}

/// Merge-readiness data returned by the GraphQL query.
///
/// Enum-valued fields are normalized to lowercase where appropriate so
/// downstream evaluation logic can share behavior with the REST path, which
/// returns already-lowercase strings. Review `state` is the exception — it
/// intentionally preserves GitHub's SCREAMING_SNAKE_CASE to match the REST
/// `ReviewApiResponse.state` format that the shared `evaluate_reviews`
/// function compares against.
#[derive(Debug)]
pub(crate) struct MergeReadinessData {
    // head_sha and labels are fetched by the query (per #727 acceptance
    // criteria) but not yet consumed by merge-readiness evaluation. Kept on
    // the struct so a follow-up can use the same query to avoid the separate
    // PR-details and labels REST calls elsewhere in pr_monitor.
    #[allow(dead_code)]
    pub head_sha: String,
    pub draft: bool,
    /// `Some(true)` when GitHub reports `MERGEABLE`, `Some(false)` for
    /// `CONFLICTING`, `None` for `UNKNOWN` (still computing).
    pub mergeable: Option<bool>,
    pub author_login: String,
    pub reviews: Vec<ReviewInfo>,
    pub check_runs: Vec<CheckRunInfo>,
    pub status_contexts: Vec<StatusContextInfo>,
    /// Top-level rollup state aggregating all contexts (`success`, `pending`,
    /// `failure`, `error`, `expected`). `None` when no commits / no checks
    /// exist on the head commit, or when it counts superseded check runs.
    /// Lower-cased to match REST conventions.
    pub rollup_state: Option<String>,
    #[allow(dead_code)]
    pub labels: Vec<String>,
    /// `true` if any of the paginated sub-connections (reviews, rollup
    /// contexts) reported `hasNextPage`. The caller should treat this as a
    /// signal to fall back to REST so no data is silently dropped.
    pub has_more_pages: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ReviewInfo {
    /// The ID that REST reports.
    pub id: Option<String>,
    pub state: String,
    pub author_login: String,
    /// `User`, `Bot`, ...; `None` if the account was deleted.
    pub author_kind: Option<String>,
    pub author_association: Option<String>,
}

impl ReviewInfo {
    pub(crate) fn author(&self) -> Author<'_> {
        Author {
            login: &self.author_login,
            kind: self.author_kind.as_deref(),
            association: self.author_association.as_deref(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CheckRunInfo {
    pub status: Option<String>,
    pub conclusion: Option<String>,
}

impl CheckResult for CheckRunInfo {
    fn is_skipped(&self) -> bool {
        self.conclusion.as_deref() == Some("skipped")
    }

    fn is_cancelled(&self) -> bool {
        self.conclusion.as_deref() == Some("cancelled")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StatusContextInfo {
    pub state: String,
}

/// Fetch merge-readiness data for a PR via a single GraphQL query.
///
/// Returns [`FetchOutcome::Unavailable`] when the GraphQL endpoint cannot be
/// reached (404/403) or reports a transport-level error indicating GraphQL
/// is disabled. Query-level "not found" errors (e.g., PR doesn't exist) are
/// returned as `Err`.
pub(crate) async fn fetch_pr_merge_data(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
    cache: bool,
) -> Result<FetchOutcome> {
    let number_arg = format!("number={pr_number}");
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let query_arg = format!("query={QUERY}");

    let mut args = vec![
        "api",
        "graphql",
        "-f",
        query_arg.as_str(),
        "-F",
        owner_arg.as_str(),
        "-F",
        repo_arg.as_str(),
        "-F",
        number_arg.as_str(),
    ];
    args.extend(crate::merge_readiness::cache_flags(cache));
    let output = github::gh_api_with_retry(host, &args, DEFAULT_MAX_RETRIES).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_graphql_unavailable(&stderr) || is_workflow_run_unavailable(&stderr) {
            log::info!(
                "GraphQL unavailable for {}/{} PR #{}: {}. Falling back to REST.",
                owner,
                repo,
                pr_number,
                stderr.trim()
            );
            return Ok(FetchOutcome::Unavailable);
        }
        anyhow::bail!(
            "GraphQL merge-readiness query failed for {}/{} PR #{}: {}",
            owner,
            repo,
            pr_number,
            stderr.trim()
        );
    }

    let parsed: GqlResponse = serde_json::from_slice(&output.stdout)
        .context("Failed to parse GraphQL merge-readiness response")?;

    parse_response(parsed).map(FetchOutcome::Available)
}

/// A submitted (non-`PENDING`) review from the poll query.
#[derive(Debug, Clone)]
pub(crate) struct PollReview {
    pub id: u64,
    /// SCREAMING_SNAKE_CASE (`APPROVED`, `CHANGES_REQUESTED`, ...), matching REST.
    pub state: String,
    pub submitted_at: DateTime<Utc>,
    pub body: String,
    pub author_login: String,
    pub author_kind: Option<String>,
    pub author_association: Option<String>,
}

/// An issue (conversation) comment from the poll query, oldest first.
#[derive(Debug, Clone)]
pub(crate) struct PollComment {
    /// Global node ID; equals the REST `node_id`, so it is a stable dedup key
    /// across both paths. Empty only if the server omitted it.
    pub node_id: String,
    /// The author's profile name (users only), when set.
    pub author_name: Option<String>,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub author_login: String,
    pub author_kind: Option<String>,
    pub author_association: Option<String>,
}

/// Everything a PR poll needs, from one uncached GraphQL query.
///
/// Each paginated connection has its own overflow flag so a caller falls back
/// to REST only for the connections it actually consumes.
#[derive(Debug)]
pub(crate) struct PrPollData {
    /// REST-style state: `open` or `closed` (merged PRs are `closed` + `merged`).
    pub state: String,
    pub merged: bool,
    pub draft: bool,
    /// `Some(true)` = `MERGEABLE`, `Some(false)` = `CONFLICTING`, `None` = computing.
    pub mergeable: Option<bool>,
    pub head_sha: String,
    pub author_login: String,
    #[allow(dead_code)] // part of the polled PR snapshot; not yet consumed
    pub created_at: DateTime<Utc>,
    pub labels: Vec<String>,
    /// Submitted reviews only (`PENDING` and `submittedAt: null` are dropped).
    pub reviews: Vec<PollReview>,
    pub comments: Vec<PollComment>,
    pub check_runs: Vec<CheckRunInfo>,
    pub status_contexts: Vec<StatusContextInfo>,
    pub rollup_state: Option<String>,
    pub labels_has_more: bool,
    pub reviews_has_more: bool,
    /// A submitted review had a null `databaseId`, so its inline comments
    /// can't be fetched by id; callers that use reviews must fall back.
    pub reviews_missing_id: bool,
    pub contexts_has_more: bool,
    /// More comments exist before the returned window.
    pub comments_has_previous: bool,
}

impl PrPollData {
    /// Reviews are incomplete or unusable from this payload.
    pub(crate) fn reviews_need_rest(&self) -> bool {
        self.reviews_has_more || self.reviews_missing_id
    }

    /// The `comments(last: 100)` window may not cover everything at or after
    /// `since`: older comments exist and either the window is empty or its
    /// oldest comment is not older than `since`.
    pub(crate) fn comments_need_rest(&self, since: DateTime<Utc>) -> bool {
        self.comments_has_previous
            && self
                .comments
                .first()
                .map_or(true, |oldest| oldest.created_at >= since)
    }

    /// View as merge-readiness data for `evaluate_graphql_data`.
    pub(crate) fn to_merge_data(&self) -> MergeReadinessData {
        MergeReadinessData {
            head_sha: self.head_sha.clone(),
            draft: self.draft,
            mergeable: self.mergeable,
            author_login: self.author_login.clone(),
            reviews: self
                .reviews
                .iter()
                .map(|r| ReviewInfo {
                    id: Some(r.id.to_string()),
                    state: r.state.clone(),
                    author_login: r.author_login.clone(),
                    author_kind: r.author_kind.clone(),
                    author_association: r.author_association.clone(),
                })
                .collect(),
            check_runs: self.check_runs.clone(),
            status_contexts: self.status_contexts.clone(),
            rollup_state: self.rollup_state.clone(),
            labels: self.labels.clone(),
            has_more_pages: self.reviews_need_rest() || self.contexts_has_more,
        }
    }
}

/// Fetch everything a PR poll needs in one **uncached** GraphQL query (1 point).
///
/// Uncached so re-entries after pushes, replies, or escalations never see
/// stale data. Rate-limit failures are returned as `Err` (never mapped to
/// [`FetchOutcome::Unavailable`]) so callers back off instead of burning REST
/// quota.
pub(crate) async fn fetch_pr_poll_data(
    host: &str,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> Result<FetchOutcome<PrPollData>> {
    let number_arg = format!("number={pr_number}");
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let query_arg = format!("query={POLL_QUERY}");
    let args = [
        "api",
        "graphql",
        "-f",
        query_arg.as_str(),
        "-f",
        owner_arg.as_str(),
        "-f",
        repo_arg.as_str(),
        "-F",
        number_arg.as_str(),
    ];
    // Return rate limits immediately: callers (lab wake scan, monitor) back off
    // themselves, and sleeping here would stall issue dispatch.
    let output = github::gh_api_return_on_rate_limit(host, &args, DEFAULT_MAX_RETRIES).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Classify the raw failure before adding request metadata below.
        // The body can carry a structured RATE_LIMITED error even when stderr
        // is generic (or partial data is present).
        if let Some(msg) = rate_limit_in_body(&output.stdout) {
            return Err(GraphqlRateLimited(msg).into());
        }
        if is_graphql_rate_limited(&stderr) {
            return Err(GraphqlRateLimited(stderr.trim().to_string()).into());
        }
        if poll_stderr_is_unavailable(&stderr) {
            log::info!(
                "GraphQL unavailable for {}/{} PR #{}: {}. Falling back to REST.",
                owner,
                repo,
                pr_number,
                stderr.trim()
            );
            return Ok(FetchOutcome::Unavailable);
        }
        anyhow::bail!(
            "GraphQL poll query failed for {}/{} PR #{}: {}",
            owner,
            repo,
            pr_number,
            stderr.trim()
        );
    }

    let parsed: PollResponse =
        serde_json::from_slice(&output.stdout).context("Failed to parse GraphQL poll response")?;
    parse_poll_response(parsed).map(FetchOutcome::Available)
}

/// A GraphQL call was rate limited. Carried as a typed error so callers
/// classify it structurally instead of substring-matching a message that may
/// contain unrelated numbers (e.g. PR #429). The message always contains
/// "rate limit" so string-based handlers (e.g. `monitor.rs`) still recognize it.
#[derive(Debug)]
pub(crate) struct GraphqlRateLimited(pub String);

impl std::fmt::Display for GraphqlRateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GraphQL API rate limit exceeded: {}", self.0)
    }
}

impl std::error::Error for GraphqlRateLimited {}

/// Strict rate-limit detection for raw GraphQL failure text. Unlike
/// [`github::is_rate_limit_error`] it does not match a bare standalone `429`
/// or a `rate-limit` embedded in a name, which can be a PR number or
/// repository echoed in an unrelated error.
fn is_graphql_rate_limited(text: &str) -> bool {
    let lower = text.to_lowercase();
    const PHRASES: [&str; 17] = [
        "rate limit",
        "too many requests",
        "http 429",
        "http/1.1 429",
        "http/2 429",
        "http/2.0 429",
        "status: 429",
        "status 429",
        "status=429",
        "status code 429",
        "status code: 429",
        "status_code: 429",
        "status_code 429",
        "\"status\":\"429\"",
        "\"status\":429",
        "\"status\": \"429\"",
        "\"status\": 429",
    ];
    PHRASES.iter().any(|p| lower.contains(p))
        || contains_standalone(&lower, "rate-limit")
        || contains_standalone(&lower, "rate_limited")
}

/// `needle` appears as its own token: not glued to a path (`org/rate-limit`),
/// an identifier, or a quote/`#` reference.
fn contains_standalone(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(i, _)| {
        let before = haystack[..i].chars().next_back();
        let after = haystack[i + needle.len()..].chars().next();
        let ok_before = before.is_none_or_ws_or(&['(', '[', ':', ',', ';']);
        let ok_after = after.is_none_or_ws_or(&[')', ']', '.', ':', ',', ';', '!']);
        ok_before && ok_after
    })
}

trait BoundaryChar {
    fn is_none_or_ws_or(&self, extra: &[char]) -> bool;
}

impl BoundaryChar for Option<char> {
    fn is_none_or_ws_or(&self, extra: &[char]) -> bool {
        match self {
            None => true,
            Some(c) => c.is_whitespace() || extra.contains(c),
        }
    }
}

/// Rate-limit marker in a `gh api graphql` JSON body (`errors[].type` or
/// message). `gh` exits nonzero when the body carries errors, so the body must
/// be inspected as well as stderr.
fn rate_limit_in_body(stdout: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    v.get("errors")?.as_array()?.iter().find_map(|e| {
        let message = e.get("message").and_then(|m| m.as_str()).unwrap_or("");
        let is_type = e.get("type").and_then(|t| t.as_str()) == Some("RATE_LIMITED");
        (is_type || is_graphql_rate_limited(message)).then(|| message.to_string())
    })
}

/// Whether a failed poll call means GraphQL is unavailable (REST fallback).
/// Rate limits are checked first: they must propagate to the caller's backoff
/// rather than trigger a REST fallback.
fn poll_stderr_is_unavailable(stderr: &str) -> bool {
    !is_graphql_rate_limited(stderr)
        && (is_graphql_unavailable(stderr) || is_workflow_run_unavailable(stderr))
}

#[cfg(test)]
pub(crate) fn parse_poll_response_for_test(v: serde_json::Value) -> PrPollData {
    parse_poll_response(serde_json::from_value(v).unwrap()).unwrap()
}

fn parse_poll_response(resp: PollResponse) -> Result<PrPollData> {
    if let Some(e) = resp
        .errors
        .iter()
        .find(|e| e.kind.as_deref() == Some("RATE_LIMITED") || is_graphql_rate_limited(&e.message))
    {
        return Err(GraphqlRateLimited(e.message.clone()).into());
    }
    if !resp.errors.is_empty() {
        let messages: Vec<String> = resp.errors.iter().map(|e| e.message.clone()).collect();
        anyhow::bail!("GraphQL query returned errors: {}", messages.join("; "));
    }
    let pr = resp
        .data
        .and_then(|d| d.repository)
        .context("GraphQL response missing repository")?
        .pull_request
        .context("GraphQL response missing pullRequest")?;

    let (state, merged) = match pr.state.as_str() {
        "MERGED" => ("closed", true),
        "CLOSED" => ("closed", false),
        _ => ("open", false),
    };
    let mergeable = match pr.mergeable.as_str() {
        "MERGEABLE" => Some(true),
        "CONFLICTING" => Some(false),
        _ => None,
    };
    let author_login = pr
        .author
        .map(|a| a.login)
        .unwrap_or_else(|| GHOST_PR_AUTHOR.to_string());

    // Skip PENDING drafts and unsubmitted reviews before validating
    // `databaseId`, so a draft review never triggers a spurious REST fallback.
    let mut reviews = Vec::new();
    let mut reviews_missing_id = false;
    for (idx, r) in pr.reviews.nodes.into_iter().enumerate() {
        if r.state == "PENDING" {
            continue;
        }
        let Some(submitted_at) = r.submitted_at else {
            continue;
        };
        let Some(id) = r
            .full_database_id
            .as_deref()
            .and_then(|v| v.parse::<u64>().ok())
        else {
            reviews_missing_id = true;
            continue;
        };
        reviews.push(PollReview {
            id,
            state: r.state,
            submitted_at,
            body: r.body.unwrap_or_default(),
            author_kind: r.author.as_ref().and_then(|a| a.kind.clone()),
            author_association: r.author_association,
            author_login: r
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| format!("{GHOST_REVIEW_AUTHOR_PREFIX}{idx}>")),
        });
    }

    let comments: Vec<PollComment> = pr
        .comments
        .nodes
        .into_iter()
        .enumerate()
        .map(|(idx, c)| PollComment {
            node_id: c.id.unwrap_or_default(),
            author_name: c.author.as_ref().and_then(|a| a.name.clone()),
            body: c.body,
            created_at: c.created_at,
            author_kind: c.author.as_ref().and_then(|a| a.kind.clone()),
            author_association: c.author_association,
            author_login: c
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| format!("{GHOST_COMMENT_AUTHOR_PREFIX}{idx}>")),
        })
        .collect();

    let checks = parse_checks(pr.commits);

    Ok(PrPollData {
        state: state.to_string(),
        merged,
        draft: pr.is_draft,
        mergeable,
        head_sha: pr.head_ref_oid,
        author_login,
        created_at: pr.created_at,
        labels: pr.labels.nodes.into_iter().map(|l| l.name).collect(),
        reviews,
        comments,
        check_runs: checks.check_runs,
        status_contexts: checks.status_contexts,
        rollup_state: checks.rollup_state,
        labels_has_more: pr.labels.page_info.has_next_page,
        reviews_has_more: pr.reviews.page_info.has_next_page,
        reviews_missing_id,
        contexts_has_more: checks.has_more,
        comments_has_previous: pr.comments.page_info.has_previous_page,
    })
}

/// Run a GraphQL `gh api graphql` call through [`github::gh_api_with_retry`]
/// (per-attempt timeout, transient retry). `args` are the arguments after
/// `api graphql`, e.g. `["-f", "query=...", "-F", "n=1"]`.
///
/// Returns `Ok(Some(stdout))` on success, `Ok(None)` when the GraphQL endpoint
/// is unavailable (see [`is_graphql_unavailable`]; caller should fall back to
/// REST), and `Err` for any other failure.
pub(crate) async fn run_graphql_query(host: &str, args: &[&str]) -> Result<Option<String>> {
    let mut full = vec!["api", "graphql"];
    full.extend_from_slice(args);
    let output = github::gh_api_with_retry(host, &full, DEFAULT_MAX_RETRIES).await?;
    interpret_graphql_output(&output)
}

fn interpret_graphql_output(output: &std::process::Output) -> Result<Option<String>> {
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A 403 rate-limit response also matches `is_graphql_unavailable`; it must
    // surface as an error rather than trigger a REST fallback.
    if is_graphql_unavailable(&stderr) && !github::is_rate_limit_error(&stderr) {
        return Ok(None);
    }
    anyhow::bail!("GraphQL query failed: {}", stderr.trim())
}

/// Returns `true` when `stderr` suggests the GraphQL endpoint itself is not
/// available (as opposed to a per-query error). This is how GHES installs
/// without GraphQL typically present themselves.
pub(crate) fn is_graphql_unavailable(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    // 404/403 on the /graphql endpoint itself, or "not supported" messaging.
    (lower.contains("404") && lower.contains("not found"))
        || (lower.contains("403") && lower.contains("forbidden"))
        || (lower.contains("401") && lower.contains("unauthorized"))
        || lower.contains("graphql is not supported")
        || lower.contains("graphql not enabled")
}

/// Whether a query failed because it asks for the workflow of check runs: the
/// token may not read workflow runs, or an older GHES lacks the `event` field.
/// REST still works then.
pub(crate) fn is_workflow_run_unavailable(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("resource not accessible by")
        || lower.contains("doesn't exist on type 'workflowrun'")
}

/// Whether a query failed because an older GHES lacks `fullDatabaseId`, the ID of
/// a review or inline comment. REST has it.
pub(crate) fn is_full_database_id_unavailable(stderr: &str) -> bool {
    stderr
        .to_lowercase()
        .contains("field 'fulldatabaseid' doesn't exist")
}

fn parse_response(resp: GqlResponse) -> Result<MergeReadinessData> {
    if !resp.errors.is_empty() {
        let messages: Vec<String> = resp.errors.iter().map(|e| e.message.clone()).collect();
        anyhow::bail!("GraphQL query returned errors: {}", messages.join("; "));
    }

    let repository = resp
        .data
        .and_then(|d| d.repository)
        .context("GraphQL response missing repository")?;
    let pr = repository
        .pull_request
        .context("GraphQL response missing pullRequest")?;

    let mergeable = match pr.mergeable.as_str() {
        "MERGEABLE" => Some(true),
        "CONFLICTING" => Some(false),
        _ => None, // UNKNOWN or anything unexpected
    };

    // Null authors (ghost/deleted users) must never match each other via
    // empty-string equality, or the self-review exception in
    // `evaluate_reviews` would fire for a ghost-authored PR with a
    // ghost-authored review. Use distinct sentinels containing `<`, which is
    // invalid in a GitHub login, so collisions with real users or between
    // sentinels are impossible.
    let author_login = pr
        .author
        .map(|a| a.login)
        .unwrap_or_else(|| GHOST_PR_AUTHOR.to_string());

    let has_more_pages = pr.reviews.page_info.has_next_page || pr.labels.page_info.has_next_page;

    // Review states are intentionally left in SCREAMING_SNAKE_CASE to match
    // the REST `ReviewApiResponse.state` format that `evaluate_reviews`
    // already compares against (e.g. `"APPROVED"`, `"CHANGES_REQUESTED"`).
    // Normalizing would require updating the shared evaluator.
    let reviews: Vec<ReviewInfo> = pr
        .reviews
        .nodes
        .into_iter()
        .enumerate()
        .map(|(idx, r)| ReviewInfo {
            id: r.full_database_id,
            state: r.state,
            author_kind: r.author.as_ref().and_then(|a| a.kind.clone()),
            author_association: r.author_association,
            author_login: r
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| format!("{GHOST_REVIEW_AUTHOR_PREFIX}{idx}>")),
        })
        .collect();

    let labels: Vec<String> = pr.labels.nodes.into_iter().map(|l| l.name).collect();

    let checks = parse_checks(pr.commits);

    Ok(MergeReadinessData {
        head_sha: pr.head_ref_oid,
        draft: pr.is_draft,
        mergeable,
        author_login,
        reviews,
        check_runs: checks.check_runs,
        status_contexts: checks.status_contexts,
        rollup_state: checks.rollup_state,
        labels,
        has_more_pages: has_more_pages || checks.has_more,
    })
}

/// The checks of a PR's head commit.
#[derive(Default)]
struct HeadChecks {
    check_runs: Vec<CheckRunInfo>,
    status_contexts: Vec<StatusContextInfo>,
    rollup_state: Option<String>,
    has_more: bool,
}

/// Reads the head commit's rollup, without superseded check runs.
fn parse_checks(commits: GqlCommitConnection) -> HeadChecks {
    let Some(rollup) = commits
        .nodes
        .into_iter()
        .next()
        .and_then(|n| n.commit.status_check_rollup)
    else {
        return HeadChecks::default();
    };

    let mut runs = Vec::new();
    let mut status_contexts = Vec::new();
    for ctx in rollup.contexts.nodes {
        match ctx.typename.as_str() {
            "CheckRun" => runs.push((
                ctx.source,
                CheckRunInfo {
                    status: ctx.status.map(|s| normalize_enum(&s)),
                    conclusion: ctx.conclusion.map(|c| normalize_enum(&c)),
                },
            )),
            "StatusContext" => {
                if let Some(state) = ctx.state {
                    status_contexts.push(StatusContextInfo {
                        state: normalize_enum(&state),
                    });
                }
            }
            // Unknown context type — ignore. Unknown types contribute
            // no signal, and silently including them would risk
            // misclassifying CI state.
            _ => {}
        }
    }

    let total = runs.len();
    let check_runs = check_source::latest(runs);
    // GitHub's aggregate still counts superseded runs, so it says nothing
    // once there are any. The single contexts are judged instead.
    let rollup_state = rollup
        .state
        .as_deref()
        .map(normalize_enum)
        .filter(|_| check_runs.len() == total);
    HeadChecks {
        check_runs,
        status_contexts,
        rollup_state,
        has_more: rollup.contexts.page_info.has_next_page,
    }
}

/// GraphQL enum values are SCREAMING_SNAKE_CASE. Lower-case them to match the
/// REST representation used by the existing evaluation logic.
fn normalize_enum(s: &str) -> String {
    s.to_ascii_lowercase()
}

// --- GraphQL response types ---

#[derive(Debug, Deserialize)]
struct GqlResponse {
    #[serde(default)]
    data: Option<GqlData>,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Debug, Deserialize)]
struct GqlError {
    message: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlData {
    repository: Option<GqlRepository>,
}

#[derive(Debug, Deserialize)]
struct GqlRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<GqlPullRequest>,
}

#[derive(Debug, Deserialize)]
struct GqlPullRequest {
    #[serde(rename = "isDraft")]
    is_draft: bool,
    mergeable: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    author: Option<GqlAuthor>,
    labels: GqlLabelConnection,
    reviews: GqlReviewConnection,
    commits: GqlCommitConnection,
}

#[derive(Debug, Deserialize)]
struct GqlAuthor {
    #[serde(rename = "__typename", default)]
    kind: Option<String>,
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GqlLabelConnection {
    #[serde(default)]
    nodes: Vec<GqlLabel>,
    #[serde(rename = "pageInfo", default)]
    page_info: GqlPageInfo,
}

#[derive(Debug, Deserialize)]
struct GqlLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct GqlReviewConnection {
    #[serde(default)]
    nodes: Vec<GqlReview>,
    #[serde(rename = "pageInfo", default)]
    page_info: GqlPageInfo,
}

#[derive(Debug, Default, Deserialize)]
struct GqlPageInfo {
    #[serde(rename = "hasNextPage", default)]
    has_next_page: bool,
}

#[derive(Debug, Deserialize)]
struct GqlReview {
    #[serde(rename = "fullDatabaseId", default)]
    full_database_id: Option<String>,
    state: String,
    author: Option<GqlAuthor>,
    #[serde(rename = "authorAssociation", default)]
    author_association: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GqlCommitConnection {
    #[serde(default)]
    nodes: Vec<GqlCommitNode>,
}

#[derive(Debug, Deserialize)]
struct GqlCommitNode {
    commit: GqlCommit,
}

#[derive(Debug, Deserialize)]
struct GqlCommit {
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<GqlRollup>,
}

#[derive(Debug, Deserialize)]
struct GqlRollup {
    /// Top-level aggregate state (`SUCCESS` | `PENDING` | `FAILURE` | `ERROR`
    /// | `EXPECTED`). Not paginated, so it remains accurate even when
    /// `contexts` exceeds our page size.
    #[serde(default)]
    state: Option<String>,
    contexts: GqlContextConnection,
}

#[derive(Debug, Deserialize)]
struct GqlContextConnection {
    #[serde(default)]
    nodes: Vec<GqlContext>,
    #[serde(rename = "pageInfo", default)]
    page_info: GqlPageInfo,
}

/// Flattened context node. Accepts both `CheckRun` and `StatusContext`
/// variants from the `StatusCheckRollupContext` union.
#[derive(Debug, Deserialize)]
struct GqlContext {
    #[serde(rename = "__typename")]
    typename: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(flatten)]
    source: CheckSource,
}

// --- Poll query response types ---

#[derive(Debug, Deserialize)]
struct PollResponse {
    #[serde(default)]
    data: Option<PollData>,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Debug, Deserialize)]
struct PollData {
    repository: Option<PollRepository>,
}

#[derive(Debug, Deserialize)]
struct PollRepository {
    #[serde(rename = "pullRequest")]
    pull_request: Option<PollPullRequest>,
}

#[derive(Debug, Deserialize)]
struct PollPullRequest {
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    mergeable: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(rename = "createdAt")]
    created_at: DateTime<Utc>,
    author: Option<GqlAuthor>,
    labels: GqlLabelConnection,
    reviews: PollReviewConnection,
    comments: PollCommentConnection,
    commits: GqlCommitConnection,
}

#[derive(Debug, Deserialize)]
struct PollReviewConnection {
    #[serde(default)]
    nodes: Vec<PollReviewNode>,
    #[serde(rename = "pageInfo", default)]
    page_info: GqlPageInfo,
}

#[derive(Debug, Deserialize)]
struct PollReviewNode {
    /// `BigInt` serialized as a string; the 32-bit `databaseId` Int can't
    /// represent large review IDs.
    #[serde(rename = "fullDatabaseId", default)]
    full_database_id: Option<String>,
    state: String,
    #[serde(rename = "submittedAt", default)]
    submitted_at: Option<DateTime<Utc>>,
    #[serde(default)]
    body: Option<String>,
    author: Option<GqlAuthor>,
    #[serde(rename = "authorAssociation", default)]
    author_association: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PollCommentConnection {
    #[serde(default)]
    nodes: Vec<PollCommentNode>,
    #[serde(rename = "pageInfo", default)]
    page_info: PollPrevPageInfo,
}

#[derive(Debug, Default, Deserialize)]
struct PollPrevPageInfo {
    #[serde(rename = "hasPreviousPage", default)]
    has_previous_page: bool,
}

#[derive(Debug, Deserialize)]
struct PollCommentNode {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(rename = "createdAt")]
    created_at: DateTime<Utc>,
    author: Option<PollCommentAuthor>,
    #[serde(rename = "authorAssociation", default)]
    author_association: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PollCommentAuthor {
    #[serde(rename = "__typename", default)]
    kind: Option<String>,
    #[serde(default)]
    login: String,
    #[serde(default)]
    name: Option<String>,
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn test_interpret_graphql_output() {
        use std::os::unix::process::ExitStatusExt;
        let mk = |code: i32, out: &str, err: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: out.as_bytes().to_vec(),
            stderr: err.as_bytes().to_vec(),
        };
        assert_eq!(
            super::interpret_graphql_output(&mk(0, "{}", "")).unwrap(),
            Some("{}".to_string())
        );
        assert_eq!(
            super::interpret_graphql_output(&mk(1, "", "HTTP 404: Not Found")).unwrap(),
            None
        );
        assert!(super::interpret_graphql_output(&mk(1, "", "boom")).is_err());
    }

    use super::*;

    fn parse(json: &str) -> Result<MergeReadinessData> {
        let resp: GqlResponse = serde_json::from_str(json).expect("valid json");
        parse_response(resp)
    }

    #[test]
    fn parses_typical_successful_response() {
        let json = r#"{
          "data": {
            "repository": {
              "pullRequest": {
                "isDraft": false,
                "mergeable": "MERGEABLE",
                "headRefOid": "deadbeef",
                "author": { "login": "alice" },
                "labels": { "nodes": [{"name":"enhancement"},{"name":"gru:in-progress"}] },
                "reviews": {
                  "nodes": [
                    {"state":"APPROVED","author":{"login":"bob"}}
                  ],
                  "pageInfo": {"hasNextPage": false}
                },
                "commits": {
                  "nodes": [{
                    "commit": {
                      "statusCheckRollup": {
                        "state": "SUCCESS",
                        "contexts": {
                          "nodes": [
                            {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS"},
                            {"__typename":"StatusContext","context":"ci/legacy","state":"SUCCESS"}
                          ],
                          "pageInfo": {"hasNextPage": false}
                        }
                      }
                    }
                  }]
                }
              }
            }
          }
        }"#;

        let data = parse(json).unwrap();
        assert_eq!(data.head_sha, "deadbeef");
        assert!(!data.draft);
        assert_eq!(data.mergeable, Some(true));
        assert_eq!(data.author_login, "alice");
        assert_eq!(data.labels, vec!["enhancement", "gru:in-progress"]);
        assert_eq!(data.reviews.len(), 1);
        assert_eq!(data.reviews[0].state, "APPROVED");
        assert_eq!(data.reviews[0].author_login, "bob");
        assert_eq!(data.check_runs.len(), 1);
        assert_eq!(data.check_runs[0].status.as_deref(), Some("completed"));
        assert_eq!(data.check_runs[0].conclusion.as_deref(), Some("success"));
        assert_eq!(data.status_contexts.len(), 1);
        assert_eq!(data.status_contexts[0].state, "success");
        assert_eq!(data.rollup_state.as_deref(), Some("success"));
        assert!(!data.has_more_pages);
    }

    #[test]
    fn parses_conflicting_and_unknown_mergeable() {
        let conflicting = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "CONFLICTING",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        assert_eq!(parse(conflicting).unwrap().mergeable, Some(false));

        let unknown = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "UNKNOWN",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        assert_eq!(parse(unknown).unwrap().mergeable, None);
    }

    #[test]
    fn parses_draft_pr() {
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": true,
            "mergeable": "UNKNOWN",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        let data = parse(json).unwrap();
        assert!(data.draft);
    }

    #[test]
    fn parses_null_rollup() {
        // A brand-new PR with no commits yet or no CI wired up — statusCheckRollup is null.
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}
        }}}}"#;
        let data = parse(json).unwrap();
        assert!(data.check_runs.is_empty());
        assert!(data.status_contexts.is_empty());
    }

    #[test]
    fn parses_null_author_login() {
        // Ghost/deleted users yield null author. Should not crash.
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": null,
            "labels": {"nodes": []},
            "reviews": {"nodes": [
              {"state":"APPROVED","author": null}
            ], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        let data = parse(json).unwrap();
        // Ghost authors get distinct sentinels, so the self-review exception
        // can't accidentally fire for ghost-authored PR + ghost reviewer.
        assert_eq!(data.author_login, GHOST_PR_AUTHOR);
        assert_eq!(data.reviews[0].author_login, "<ghost-review-author-0>");
        assert_ne!(data.author_login, data.reviews[0].author_login);
    }

    #[test]
    fn ghost_pr_author_does_not_match_ghost_reviewer() {
        // Regression test for #855 inline comment: null author logins must
        // never allow the self-review exception to pass.
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": null,
            "labels": {"nodes": []},
            "reviews": {"nodes": [
              {"state":"COMMENTED","author": null},
              {"state":"COMMENTED","author": null}
            ], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        let data = parse(json).unwrap();
        assert_ne!(data.author_login, data.reviews[0].author_login);
        assert_ne!(data.author_login, data.reviews[1].author_login);
        assert_ne!(data.reviews[0].author_login, data.reviews[1].author_login);
    }

    #[test]
    fn flags_pagination_overflow() {
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":true}},
            "commits": {"nodes": []}
        }}}}"#;
        assert!(parse(json).unwrap().has_more_pages);
    }

    #[test]
    fn flags_pagination_overflow_on_labels() {
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": [], "pageInfo": {"hasNextPage": true}},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": []}
        }}}}"#;
        assert!(parse(json).unwrap().has_more_pages);
    }

    #[test]
    fn flags_pagination_overflow_on_rollup() {
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {
              "contexts": {
                "nodes": [],
                "pageInfo": {"hasNextPage": true}
              }
            }}}]}
        }}}}"#;
        assert!(parse(json).unwrap().has_more_pages);
    }

    #[test]
    fn ignores_unknown_context_types() {
        let json = r#"{"data":{"repository":{"pullRequest":{
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "headRefOid": "abc",
            "author": {"login":"a"},
            "labels": {"nodes": []},
            "reviews": {"nodes": [], "pageInfo":{"hasNextPage":false}},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {
              "contexts": {
                "nodes": [
                  {"__typename":"SomeFutureType"},
                  {"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}
                ],
                "pageInfo": {"hasNextPage": false}
              }
            }}}]}
        }}}}"#;
        let data = parse(json).unwrap();
        assert_eq!(data.check_runs.len(), 1);
    }

    #[test]
    fn surfaces_graphql_errors() {
        let json = r#"{
          "errors": [{"message": "Could not resolve to a PullRequest"}],
          "data": null
        }"#;
        let err = parse(json).unwrap_err();
        assert!(err.to_string().contains("Could not resolve"));
    }

    #[cfg(unix)]
    #[test]
    fn rate_limited_403_is_an_error_not_unavailable() {
        use std::os::unix::process::ExitStatusExt;
        let out = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: vec![],
            stderr: b"HTTP 403: Forbidden: API rate limit exceeded".to_vec(),
        };
        assert!(interpret_graphql_output(&out).is_err());
    }

    #[test]
    fn unavailable_detection_matches_ghes_responses() {
        assert!(is_graphql_unavailable(
            "HTTP 404: Not Found (https://ghes.example.com/api/graphql)"
        ));
        assert!(is_graphql_unavailable(
            "HTTP 403: Forbidden (graphql disabled)"
        ));
        assert!(is_graphql_unavailable(
            "HTTP 401: Unauthorized (auth proxy blocked graphql)"
        ));
        assert!(is_graphql_unavailable(
            "GraphQL is not supported on this server"
        ));
        assert!(!is_graphql_unavailable("500 Internal Server Error"));
        assert!(!is_graphql_unavailable("rate limit exceeded"));
    }

    #[test]
    fn workflow_run_errors_fall_back_to_rest() {
        for stderr in [
            "gh: Resource not accessible by personal access token",
            "gh: Field 'event' doesn't exist on type 'WorkflowRun'",
        ] {
            assert!(is_workflow_run_unavailable(stderr));
            assert!(poll_stderr_is_unavailable(stderr));
        }
        assert!(!is_workflow_run_unavailable(
            "gh: Field 'foo' doesn't exist on type 'PullRequest'"
        ));
    }

    // --- Poll query tests ---

    fn poll_json(extra_pr: &str) -> String {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{
                "state":"OPEN","isDraft":false,"mergeable":"MERGEABLE",
                "headRefOid":"abc","createdAt":"2024-01-01T00:00:00Z",
                "author":{{"login":"alice"}},
                "labels":{{"nodes":[{{"name":"gru:auto-merge"}}],"pageInfo":{{"hasNextPage":false}}}},
                "reviews":{{"nodes":[],"pageInfo":{{"hasNextPage":false}}}},
                "comments":{{"nodes":[],"pageInfo":{{"hasPreviousPage":false}}}},
                "commits":{{"nodes":[]}}
                {extra_pr}
            }}}}}}}}"#
        )
    }

    fn parse_poll(json: &str) -> Result<PrPollData> {
        parse_poll_response(serde_json::from_str(json).unwrap())
    }

    fn with_field(json: &str, key: &str, value: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(json).unwrap();
        let pr = &mut v["data"]["repository"]["pullRequest"];
        pr[key] = serde_json::from_str(value).unwrap();
        v.to_string()
    }

    #[test]
    fn poll_parses_basic_fields() {
        let d = parse_poll(&poll_json("")).unwrap();
        assert_eq!(d.state, "open");
        assert!(!d.merged);
        assert_eq!(d.mergeable, Some(true));
        assert_eq!(d.head_sha, "abc");
        assert_eq!(d.author_login, "alice");
        assert_eq!(d.labels, vec!["gru:auto-merge"]);
        assert!(d.rollup_state.is_none());
    }

    #[test]
    fn poll_maps_merged_and_closed_state() {
        let m = parse_poll(&with_field(&poll_json(""), "state", r#""MERGED""#)).unwrap();
        assert_eq!((m.state.as_str(), m.merged), ("closed", true));
        let c = parse_poll(&with_field(&poll_json(""), "state", r#""CLOSED""#)).unwrap();
        assert_eq!((c.state.as_str(), c.merged), ("closed", false));
    }

    #[test]
    fn poll_skips_pending_and_unsubmitted_before_id_check() {
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":null,"state":"PENDING","submittedAt":null,"body":"","author":{"login":"bob"}},
            {"fullDatabaseId":null,"state":"COMMENTED","submittedAt":null,"body":"","author":{"login":"bob"}},
            {"fullDatabaseId":"7","state":"APPROVED","submittedAt":"2024-01-02T00:00:00Z","body":"ok","author":{"login":"carol"}}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert_eq!(d.reviews.len(), 1);
        assert_eq!(d.reviews[0].id, 7);
        assert_eq!(d.reviews[0].state, "APPROVED");
        assert!(!d.reviews_missing_id);
        assert!(!d.reviews_need_rest());
    }

    #[test]
    fn poll_flags_submitted_review_missing_database_id() {
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":null,"state":"APPROVED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":{"login":"carol"}}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert!(d.reviews.is_empty());
        assert!(d.reviews_missing_id);
        assert!(d.reviews_need_rest());
    }

    #[test]
    fn poll_ghost_authors_get_distinct_sentinels() {
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":"1","state":"COMMENTED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":null},
            {"fullDatabaseId":"2","state":"COMMENTED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":null}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let comments = r#"{"nodes":[
            {"databaseId":3,"body":"a","createdAt":"2024-01-02T00:00:00Z","author":null},
            {"databaseId":4,"body":"b","createdAt":"2024-01-02T00:00:00Z","author":null}
        ],"pageInfo":{"hasPreviousPage":false}}"#;
        let json = with_field(&poll_json(""), "reviews", reviews);
        let json = with_field(&json, "comments", comments);
        let json = with_field(&json, "author", "null");
        let d = parse_poll(&json).unwrap();
        assert_eq!(d.author_login, GHOST_PR_AUTHOR);
        assert_ne!(d.reviews[0].author_login, d.reviews[1].author_login);
        assert!(d.reviews[0]
            .author_login
            .starts_with("<ghost-review-author-"));
        assert_ne!(d.comments[0].author_login, d.comments[1].author_login);
        assert!(d.comments[0]
            .author_login
            .starts_with("<ghost-comment-author-"));
        assert_ne!(d.reviews[0].author_login, d.author_login);
    }

    #[test]
    fn poll_normalizes_check_runs_but_not_review_state() {
        let commits = r#"{"nodes":[{"commit":{"statusCheckRollup":{"state":"FAILURE","contexts":{
            "nodes":[
              {"__typename":"CheckRun","name":"t","status":"COMPLETED","conclusion":"TIMED_OUT"},
              {"__typename":"StatusContext","context":"ci","state":"SUCCESS"}
            ],"pageInfo":{"hasNextPage":false}}}}}]}"#;
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":"1","state":"CHANGES_REQUESTED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":{"login":"x"}}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let json = with_field(&poll_json(""), "commits", commits);
        let json = with_field(&json, "reviews", reviews);
        let d = parse_poll(&json).unwrap();
        assert_eq!(d.check_runs[0].status.as_deref(), Some("completed"));
        assert_eq!(d.check_runs[0].conclusion.as_deref(), Some("timed_out"));
        assert_eq!(d.status_contexts[0].state, "success");
        assert_eq!(d.rollup_state.as_deref(), Some("failure"));
        assert_eq!(d.reviews[0].state, "CHANGES_REQUESTED");
    }

    #[test]
    fn poll_per_connection_overflow_flags_are_independent() {
        let labels = r#"{"nodes":[],"pageInfo":{"hasNextPage":true}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "labels", labels)).unwrap();
        assert!(d.labels_has_more);
        assert!(!d.reviews_has_more && !d.contexts_has_more && !d.comments_has_previous);
        assert!(!d.reviews_need_rest());

        let reviews = r#"{"nodes":[],"pageInfo":{"hasNextPage":true}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert!(d.reviews_has_more && d.reviews_need_rest());
        assert!(!d.labels_has_more);

        let commits = r#"{"nodes":[{"commit":{"statusCheckRollup":{"state":"PENDING","contexts":{
            "nodes":[],"pageInfo":{"hasNextPage":true}}}}}]}"#;
        let d = parse_poll(&with_field(&poll_json(""), "commits", commits)).unwrap();
        assert!(d.contexts_has_more);
        assert!(!d.reviews_has_more);
    }

    fn comment_data(has_previous: bool, created: &[&str]) -> PrPollData {
        let nodes: Vec<String> = created
            .iter()
            .enumerate()
            .map(|(i, t)| {
                format!(
                    r#"{{"databaseId":{i},"body":"b","createdAt":"{t}","author":{{"login":"u"}}}}"#
                )
            })
            .collect();
        let comments = format!(
            r#"{{"nodes":[{}],"pageInfo":{{"hasPreviousPage":{has_previous}}}}}"#,
            nodes.join(",")
        );
        parse_poll(&with_field(&poll_json(""), "comments", &comments)).unwrap()
    }

    #[test]
    fn comments_boundary_logic() {
        let since: DateTime<Utc> = "2024-01-05T00:00:00Z".parse().unwrap();
        // No older comments: never needs REST.
        assert!(!comment_data(false, &[]).comments_need_rest(since));
        assert!(!comment_data(false, &["2024-01-06T00:00:00Z"]).comments_need_rest(since));
        // Older comments exist, empty window: REST.
        assert!(comment_data(true, &[]).comments_need_rest(since));
        // Oldest returned is newer than since: window may not reach back far enough.
        assert!(comment_data(true, &["2024-01-06T00:00:00Z"]).comments_need_rest(since));
        // Oldest returned exactly at since: REST (>=).
        assert!(comment_data(true, &["2024-01-05T00:00:00Z"]).comments_need_rest(since));
        // Oldest returned predates since: window covers everything after it.
        assert!(
            !comment_data(true, &["2024-01-04T00:00:00Z", "2024-01-06T00:00:00Z"])
                .comments_need_rest(since)
        );
    }

    #[test]
    fn poll_review_id_above_i32_max_is_parsed() {
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":"4294967296123","state":"APPROVED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":{"login":"c"}}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert_eq!(d.reviews[0].id, 4_294_967_296_123);
        assert!(POLL_QUERY.contains("fullDatabaseId"));
    }

    #[test]
    fn poll_unparseable_review_id_triggers_fallback() {
        let reviews = r#"{"nodes":[
            {"fullDatabaseId":"abc","state":"APPROVED","submittedAt":"2024-01-02T00:00:00Z","body":"","author":{"login":"c"}}
        ],"pageInfo":{"hasNextPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert!(d.reviews_need_rest());
    }

    #[test]
    fn rate_limit_classifier_ignores_repo_and_pr_names() {
        assert!(!is_graphql_rate_limited(
            "HTTP 502 for PR #429 in org/rate-limit"
        ));
        assert!(!is_graphql_rate_limited(
            "Could not resolve to a Repository with the name 'org/rate-limit'."
        ));
    }

    #[test]
    fn rate_limit_phrases_and_lookalikes() {
        for yes in [
            "secondary rate-limit hit",
            "You have exceeded a secondary rate limit",
            "gh: request failed, status: 429",
            "status=429",
            "{\"message\":\"slow down\",\"status\":\"429\"}",
            "status code: 429",
            "HTTP 429: too many requests",
            "error: RATE_LIMITED",
            "rate-limit",
        ] {
            assert!(is_graphql_rate_limited(yes), "{yes}");
        }
        for no in [
            "HTTP 502 for PR #429",
            "Could not resolve to a Repository with the name 'org/rate-limit'.",
            "repos/org/rate-limit/pulls/1 failed",
            "org/rate-limit#429",
            "my-rate-limit-bot failed",
        ] {
            assert!(!is_graphql_rate_limited(no), "{no}");
        }
    }

    #[test]
    fn rate_limit_found_in_stdout_body() {
        let body = br#"{"data":{"repository":null},"errors":[{"type":"RATE_LIMITED","message":"Slow down"}]}"#;
        assert_eq!(rate_limit_in_body(body).as_deref(), Some("Slow down"));
        let body = br#"{"errors":[{"type":"NOT_FOUND","message":"nope"}]}"#;
        assert!(rate_limit_in_body(body).is_none());
        assert!(rate_limit_in_body(b"not json").is_none());
    }

    #[test]
    fn poll_comment_node_id_is_captured() {
        let comments = r#"{"nodes":[
            {"id":"IC_abc","body":"a","createdAt":"2024-01-02T00:00:00Z","author":{"login":"u"}}
        ],"pageInfo":{"hasPreviousPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "comments", comments)).unwrap();
        assert_eq!(d.comments[0].node_id, "IC_abc");
        assert!(POLL_QUERY.contains("comments(last: 100) {\n        nodes {\n          id"));
    }

    #[test]
    fn poll_rate_limit_is_not_unavailable() {
        assert!(!poll_stderr_is_unavailable(
            "gh: API rate limit exceeded (HTTP 403) forbidden"
        ));
        assert!(poll_stderr_is_unavailable("HTTP 404: Not Found"));
    }

    #[test]
    fn poll_graphql_error_payload_surfaces_rate_limit() {
        let json = r#"{"data":null,"errors":[{"message":"API rate limit exceeded for user"}]}"#;
        let err = parse_poll(json).unwrap_err();
        assert!(err.downcast_ref::<GraphqlRateLimited>().is_some());
        assert!(github::is_rate_limit_error(&format!("{err:#}")));
    }

    #[test]
    fn poll_error_mentioning_pr_429_is_not_rate_limited() {
        let json = r#"{"data":null,"errors":[{"type":"NOT_FOUND","message":"Could not resolve to a PullRequest with the number of 429."}]}"#;
        let err = parse_poll(json).unwrap_err();
        assert!(err.downcast_ref::<GraphqlRateLimited>().is_none());
        assert!(!is_graphql_rate_limited(
            "HTTP 500 for PR #429 in owner/repo"
        ));
        assert!(is_graphql_rate_limited(
            "gh: API rate limit exceeded (HTTP 403)"
        ));
        assert!(is_graphql_rate_limited("HTTP 429: too many requests"));
    }

    #[test]
    fn poll_comment_author_name_is_captured() {
        let comments = r#"{"nodes":[
            {"databaseId":1,"body":"a","createdAt":"2024-01-02T00:00:00Z","author":{"login":"u","name":"Una U"}},
            {"databaseId":2,"body":"b","createdAt":"2024-01-02T00:00:00Z","author":{"login":"bot"}}
        ],"pageInfo":{"hasPreviousPage":false}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "comments", comments)).unwrap();
        assert_eq!(d.comments[0].author_name.as_deref(), Some("Una U"));
        assert_eq!(d.comments[1].author_name, None);
    }

    #[test]
    fn poll_to_merge_data_carries_overflow() {
        let d = parse_poll(&poll_json("")).unwrap();
        assert!(!d.to_merge_data().has_more_pages);
        let reviews = r#"{"nodes":[],"pageInfo":{"hasNextPage":true}}"#;
        let d = parse_poll(&with_field(&poll_json(""), "reviews", reviews)).unwrap();
        assert!(d.to_merge_data().has_more_pages);
    }
}
