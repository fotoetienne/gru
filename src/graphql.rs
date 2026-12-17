//! GraphQL-based merge-readiness data fetching.
//!
//! Replaces 5+ REST calls with a single GraphQL query per merge-readiness
//! check. The `repository.pullRequest` query returns PR metadata, reviews,
//! check runs, legacy status contexts, and labels in one round-trip.
//!
//! GraphQL may be disabled or misconfigured on GHES installations; callers
//! are expected to fall back to REST when [`fetch_pr_merge_data`] returns
//! [`FetchOutcome::Unavailable`].

use crate::github;
use crate::github::DEFAULT_MAX_RETRIES;
use anyhow::{Context, Result};
use serde::Deserialize;

/// Sentinels substituted for null author logins. They contain `<`, which is
/// invalid in a GitHub login, so they can never collide with a real user —
/// and the per-review suffix ensures two ghost reviewers never match each
/// other or a ghost PR author.
const GHOST_PR_AUTHOR: &str = "<ghost-pr-author>";
const GHOST_REVIEW_AUTHOR_PREFIX: &str = "<ghost-review-author-";

const QUERY: &str = r#"query($owner: String!, $repo: String!, $number: Int!) {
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
          state
          author { login }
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
}"#;

/// Outcome of attempting to fetch merge-readiness data via GraphQL.
#[derive(Debug)]
pub(crate) enum FetchOutcome {
    /// GraphQL query succeeded and returned usable data.
    Available(MergeReadinessData),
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
    /// exist on the head commit. Lower-cased to match REST conventions.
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
    pub state: String,
    pub author_login: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CheckRunInfo {
    pub status: Option<String>,
    pub conclusion: Option<String>,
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
        if is_graphql_unavailable(&stderr) {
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

    let mut has_more_pages =
        pr.reviews.page_info.has_next_page || pr.labels.page_info.has_next_page;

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
            state: r.state,
            author_login: r
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| format!("{GHOST_REVIEW_AUTHOR_PREFIX}{idx}>")),
        })
        .collect();

    let labels: Vec<String> = pr.labels.nodes.into_iter().map(|l| l.name).collect();

    let mut check_runs: Vec<CheckRunInfo> = Vec::new();
    let mut status_contexts: Vec<StatusContextInfo> = Vec::new();
    let mut rollup_state: Option<String> = None;
    if let Some(commit_node) = pr.commits.nodes.into_iter().next() {
        if let Some(rollup) = commit_node.commit.status_check_rollup {
            rollup_state = rollup.state.as_deref().map(normalize_enum);
            if rollup.contexts.page_info.has_next_page {
                has_more_pages = true;
            }
            for ctx in rollup.contexts.nodes {
                match ctx.typename.as_str() {
                    "CheckRun" => check_runs.push(CheckRunInfo {
                        status: ctx.status.map(|s| normalize_enum(&s)),
                        conclusion: ctx.conclusion.map(|c| normalize_enum(&c)),
                    }),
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
        }
    }

    Ok(MergeReadinessData {
        head_sha: pr.head_ref_oid,
        draft: pr.is_draft,
        mergeable,
        author_login,
        reviews,
        check_runs,
        status_contexts,
        rollup_state,
        labels,
        has_more_pages,
    })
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
    state: String,
    author: Option<GqlAuthor>,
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
}
