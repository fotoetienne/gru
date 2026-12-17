use crate::github::gh_cli_command;

/// Parse blocker issue numbers from an issue body.
///
/// Looks for the pattern `**Blocked by:** #X, #Y` (matching the convention
/// used by `scripts/pm.py`). Cross-repo references like `owner/repo#123`
/// are skipped with a log warning.
///
/// Returns a list of issue numbers found in the body text.
pub(crate) fn parse_blockers_from_body(body: &str) -> Vec<u64> {
    let marker = "**Blocked by:**";
    let start = match body.find(marker) {
        Some(pos) => pos + marker.len(),
        None => return vec![],
    };

    // Take the rest of the line after the marker
    let rest = &body[start..];
    let line = rest.lines().next().unwrap_or("");

    let mut blockers = Vec::new();
    for part in line.split(',') {
        let trimmed = part.trim();
        // Skip empty parts
        if trimmed.is_empty() {
            continue;
        }

        // Check for cross-repo reference (contains '/' before '#')
        if let Some(hash_pos) = trimmed.find('#') {
            let before_hash = &trimmed[..hash_pos];
            if before_hash.contains('/') {
                log::warn!(
                    "Skipping cross-repo dependency reference: {}",
                    trimmed.trim()
                );
                continue;
            }
        }

        // Extract the number after '#'
        if let Some(hash_pos) = trimmed.find('#') {
            let after_hash = &trimmed[hash_pos + 1..];
            // Take only digits
            let num_str: String = after_hash
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(num) = num_str.parse::<u64>() {
                blockers.push(num);
            }
        }
    }

    blockers
}

/// Result of interpreting the `gh api` output for the dependencies endpoint.
///
/// Separates "API supported and returned a result" from "API not available or errored".
#[derive(Debug, PartialEq)]
pub(crate) enum ApiResult {
    /// API returned 200 — the contained list is the set of open blocker issue numbers.
    Supported(Vec<u64>),
    /// API is not available (404/GHES) or returned an error (403/5xx/spawn failure).
    Unavailable,
}

/// Parse the raw output of `gh api` for the dependencies endpoint into an [`ApiResult`].
///
/// This is a pure function extracted for testability. It interprets the exit status,
/// stderr, and stdout of the `gh api` call.
pub(crate) fn parse_api_output(
    success: bool,
    stdout: &str,
    stderr: &str,
    issue_number: u64,
) -> ApiResult {
    if !success {
        if stderr.contains("404") || stderr.contains("Not Found") {
            log::debug!(
                "Dependencies API returned 404 (GHES fallback) for issue #{}",
                issue_number
            );
            return ApiResult::Unavailable;
        }
        if stderr.contains("403")
            || stderr.contains("500")
            || stderr.contains("502")
            || stderr.contains("503")
        {
            log::warn!(
                "Dependencies API returned error for issue #{}: {}",
                issue_number,
                stderr.trim(),
            );
            return ApiResult::Unavailable;
        }

        log::warn!(
            "Dependencies API failed for issue #{}: {}",
            issue_number,
            stderr.trim(),
        );
        return ApiResult::Unavailable;
    }

    let trimmed = stdout.trim();

    if trimmed.is_empty() || trimmed == "[]" || trimmed == "null" {
        return ApiResult::Supported(vec![]);
    }

    // `--paginate --jq` emits one JSON array per page; concatenate them all.
    let mut numbers = Vec::new();
    for page in serde_json::Deserializer::from_str(trimmed).into_iter::<Vec<u64>>() {
        match page {
            Ok(n) => numbers.extend(n),
            Err(e) => {
                log::warn!("Failed to parse dependencies API response: {}", e);
                return ApiResult::Unavailable;
            }
        }
    }
    ApiResult::Supported(numbers)
}

/// Process the result of running the `gh api` dependencies command.
///
/// Extracted for testability — handles both spawn failures (`Err`) and
/// output parsing (`Ok`). The `Ok` variant carries `(success, stdout, stderr)`.
pub(crate) fn interpret_api_call(
    output: Result<(bool, String, String), String>,
    issue_number: u64,
) -> Option<Vec<u64>> {
    match output {
        Err(e) => {
            log::warn!("Failed to call dependencies API: {}", e);
            None
        }
        Ok((success, stdout, stderr)) => {
            match parse_api_output(success, &stdout, &stderr, issue_number) {
                ApiResult::Supported(blockers) => Some(blockers),
                ApiResult::Unavailable => None,
            }
        }
    }
}

const BLOCKED_BY_QUERY: &str = r#"query($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    issue(number: $number) {
      blockedBy(first: 100) {
        pageInfo { hasNextPage }
        nodes { number state }
      }
    }
  }
}"#;

/// Hosts whose GraphQL schema lacks `Issue.blockedBy` (or has no GraphQL at
/// all). Probed at most once per process.
static BLOCKED_BY_UNSUPPORTED_HOSTS: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);

fn blocked_by_unsupported(host: &str) -> bool {
    BLOCKED_BY_UNSUPPORTED_HOSTS
        .lock()
        .map(|g| g.as_ref().is_some_and(|s| s.contains(host)))
        .unwrap_or(false)
}

fn mark_blocked_by_unsupported(host: &str) {
    if let Ok(mut g) = BLOCKED_BY_UNSUPPORTED_HOSTS.lock() {
        g.get_or_insert_with(Default::default)
            .insert(host.to_string());
    }
}

/// Outcome of interpreting a GraphQL `blockedBy` call.
#[derive(Debug, PartialEq)]
pub(crate) enum GraphqlBlockers {
    /// Authoritative: open blocker numbers (possibly empty).
    Open(Vec<u64>),
    /// More than one page of blockers; the caller should use REST.
    NeedsRest,
    /// Host lacks GraphQL or `Issue.blockedBy`; cache and use REST.
    Unsupported,
    /// Any other failure (rate limit, transient, parse): no REST fallback.
    Failed,
}

/// True for schema errors meaning `blockedBy` doesn't exist on this host.
fn is_blocked_by_schema_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("blockedby")
        && (lower.contains("doesn't exist")
            || lower.contains("does not exist")
            || lower.contains("undefinedfield")
            || lower.contains("cannot query field"))
}

/// Interpret the output of the `gh api graphql` blockedBy call. Pure.
pub(crate) fn parse_graphql_blockers(
    host: &str,
    success: bool,
    stdout: &str,
    stderr: &str,
    issue_number: u64,
) -> GraphqlBlockers {
    if !success {
        if crate::github::is_rate_limit_error(stderr) || crate::github::is_rate_limit_error(stdout)
        {
            log::warn!("GraphQL rate limited fetching blockers for #{issue_number}");
            return GraphqlBlockers::Failed;
        }
        // On github.com GraphQL always exists, so a 401/403/404 there is a
        // per-repo/token problem, not a missing schema: don't cache it.
        let endpoint_missing =
            host != "github.com" && crate::graphql::is_graphql_unavailable(stderr);
        if endpoint_missing
            || is_blocked_by_schema_error(stderr)
            || is_blocked_by_schema_error(stdout)
        {
            return GraphqlBlockers::Unsupported;
        }
        log::warn!(
            "GraphQL blockedBy failed for #{issue_number}: {}",
            stderr.trim()
        );
        return GraphqlBlockers::Failed;
    }

    let v: serde_json::Value = match serde_json::from_str(stdout.trim()) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("Failed to parse GraphQL blockedBy response: {e}");
            return GraphqlBlockers::Failed;
        }
    };
    if let Some(errs) = v.get("errors").filter(|e| !e.is_null()) {
        let text = errs.to_string();
        // GraphQL reports rate limits as HTTP 200 with a RATE_LIMITED error.
        if crate::github::is_rate_limit_error(&text) || text.contains("RATE_LIMITED") {
            log::warn!("GraphQL rate limited fetching blockers for #{issue_number}");
            return GraphqlBlockers::Failed;
        }
        if is_blocked_by_schema_error(&text) {
            return GraphqlBlockers::Unsupported;
        }
        log::warn!("GraphQL blockedBy returned errors for #{issue_number}: {text}");
        return GraphqlBlockers::Failed;
    }
    let Some(conn) = v.pointer("/data/repository/issue/blockedBy") else {
        log::warn!("GraphQL blockedBy response missing issue for #{issue_number}");
        return GraphqlBlockers::Failed;
    };
    if conn
        .pointer("/pageInfo/hasNextPage")
        .and_then(|b| b.as_bool())
        .unwrap_or(false)
    {
        return GraphqlBlockers::NeedsRest;
    }
    // A missing/null `nodes` is an incomplete response, not an empty list.
    let Some(nodes) = conn.get("nodes").and_then(|n| n.as_array()) else {
        log::warn!("GraphQL blockedBy response missing nodes for #{issue_number}");
        return GraphqlBlockers::Failed;
    };
    let open = nodes
        .iter()
        .filter(|n| n.get("state").and_then(|s| s.as_str()) == Some("OPEN"))
        .filter_map(|n| n.get("number").and_then(|x| x.as_u64()))
        .collect();
    GraphqlBlockers::Open(open)
}

async fn blockers_via_graphql(
    host: &str,
    owner: &str,
    repo: &str,
    issue_number: u64,
) -> GraphqlBlockers {
    let query_arg = format!("query={BLOCKED_BY_QUERY}");
    let owner_arg = format!("owner={owner}");
    let repo_arg = format!("repo={repo}");
    let number_arg = format!("number={issue_number}");
    let args = [
        "api",
        "graphql",
        "--cache",
        "60s",
        "-f",
        query_arg.as_str(),
        "-f",
        owner_arg.as_str(),
        "-f",
        repo_arg.as_str(),
        "-F",
        number_arg.as_str(),
    ];
    // Err covers shutdown, spawn failure: never fall back to REST.
    let output =
        match crate::github::gh_api_with_retry(host, &args, crate::github::DEFAULT_MAX_RETRIES)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                log::debug!("GraphQL blockedBy call for #{issue_number} not completed: {e}");
                return GraphqlBlockers::Failed;
            }
        };
    parse_graphql_blockers(
        host,
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        issue_number,
    )
}

/// Fetch open blockers for an issue via the GitHub native dependencies API.
///
/// Uses GraphQL `Issue.blockedBy` (1 point, cached 60s). Falls back to REST
/// `GET /repos/{owner}/{repo}/issues/{number}/dependencies/blocked_by` only
/// when the host lacks `blockedBy` (cached per host) or there are more than
/// 100 blockers. Rate-limit and shutdown errors never fall back to REST.
///
/// Returns `Some(blockers)` on success (even if empty). Returns `None` when
/// no API is usable — the caller should fall back to body parsing.
pub(crate) async fn get_blockers_via_api(
    host: &str,
    owner: &str,
    repo: &str,
    issue_number: u64,
) -> Option<Vec<u64>> {
    if !blocked_by_unsupported(host) {
        match blockers_via_graphql(host, owner, repo, issue_number).await {
            GraphqlBlockers::Open(b) => return Some(b),
            GraphqlBlockers::Failed => return None,
            GraphqlBlockers::NeedsRest => {}
            GraphqlBlockers::Unsupported => {
                log::info!(
                    "GraphQL Issue.blockedBy unavailable on {host}; using REST dependencies API"
                );
                mark_blocked_by_unsupported(host);
            }
        }
    }
    blockers_via_rest(host, owner, repo, issue_number).await
}

async fn blockers_via_rest(
    host: &str,
    owner: &str,
    repo: &str,
    issue_number: u64,
) -> Option<Vec<u64>> {
    let endpoint = format!(
        "repos/{}/{}/issues/{}/dependencies/blocked_by",
        owner, repo, issue_number
    );

    // A peer Minion has signalled core rate-limit exhaustion: skip the doomed
    // REST call and let the caller fall back to body parsing.
    if crate::shared_rate_limit::read_rate_limit_until(host).is_some() {
        log::debug!(
            "Skipping dependencies API for #{issue_number}: core rate limit active; using body parsing"
        );
        return None;
    }

    let mut cmd = gh_cli_command(host);
    cmd.args([
        "api",
        &endpoint,
        "--paginate",
        "--cache",
        "60s",
        "--jq",
        "[.[] | select(.state == \"open\") | .number]",
    ]);
    let call = crate::github::output_unless_shutdown(cmd);
    let result = match tokio::time::timeout(
        std::time::Duration::from_secs(crate::github::GH_PAGINATE_TIMEOUT_SECS),
        call,
    )
    .await
    {
        Ok(Ok(o)) => Ok((
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "timed out after {}s",
            crate::github::GH_PAGINATE_TIMEOUT_SECS
        )),
    };

    interpret_api_call(result, issue_number)
}

/// Resolve blockers from body text and an optional API result.
///
/// This is a pure function extracted for testability. It implements the
/// resolution policy without any I/O.
///
/// Resolution policy:
/// - Native API wins when it returns `Some` (even if the list is empty)
/// - Body text is the sole source when the API is unavailable (`None`)
/// - Results are never combined across sources
pub(crate) fn resolve_blockers(body: &str, api_result: Option<Vec<u64>>) -> Vec<u64> {
    match api_result {
        Some(api_blockers) => api_blockers,
        None => parse_blockers_from_body(body),
    }
}

/// Decide whether a listed body blocker still blocks, from the output of
/// `gh api repos/{owner}/{repo}/issues/{n} --jq .state`.
///
/// Only a successful lookup reporting `closed` clears the blocker. Any
/// failure or unexpected output keeps it blocking.
pub(crate) fn state_output_is_blocking(success: bool, stdout: &str) -> bool {
    !(success && stdout.trim().eq_ignore_ascii_case("closed"))
}

/// True when a successful lookup returned something other than `open`/`closed`
/// (e.g. empty output or `null`).
fn is_unexpected_state(stdout: &str) -> bool {
    let state = stdout.trim();
    !(state.eq_ignore_ascii_case("open") || state.eq_ignore_ascii_case("closed"))
}

fn warn_lookup_failed(number: u64, reason: impl std::fmt::Display) {
    log::warn!(
        "⚠️  Couldn't look up state of blocker #{}; treating it as blocking: {}",
        number,
        reason
    );
}

/// Look up one issue's state; returns true if it should still block.
async fn issue_is_blocking(host: &str, owner: &str, repo: &str, number: u64) -> bool {
    let endpoint = format!("repos/{}/{}/issues/{}", owner, repo, number);
    match gh_cli_command(host)
        .args(["api", &endpoint, "--cache", "60s", "--jq", ".state"])
        .output()
        .await
    {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            if !o.status.success() {
                warn_lookup_failed(number, String::from_utf8_lossy(&o.stderr).trim());
            } else if is_unexpected_state(&stdout) {
                warn_lookup_failed(number, format!("unexpected state {:?}", stdout.trim()));
            }
            state_output_is_blocking(o.status.success(), &stdout)
        }
        Err(e) => {
            warn_lookup_failed(number, e);
            true
        }
    }
}

/// Keep only candidates for which `is_blocking` returns true, preserving order.
async fn retain_blocking<F, Fut>(candidates: Vec<u64>, mut is_blocking: F) -> Vec<u64>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut open = Vec::new();
    for n in candidates {
        if is_blocking(n).await {
            open.push(n);
        }
    }
    open
}

/// Get all open blockers for an issue using both body parsing and the native API.
///
/// Resolution policy:
/// - Native API wins when it returns 200 (even if the list is empty)
/// - Body text is the sole source when the API is unavailable (404/error);
///   those issues are then checked and closed ones dropped. A failed state
///   lookup keeps the issue as a blocker.
/// - Results are never combined across sources
pub(crate) async fn get_blockers(
    host: &str,
    owner: &str,
    repo: &str,
    issue_number: u64,
    body: &str,
) -> Vec<u64> {
    let api_result = get_blockers_via_api(host, owner, repo, issue_number).await;
    let from_api = api_result.is_some();
    let candidates = resolve_blockers(body, api_result);
    if from_api {
        return candidates;
    }
    // Listed numbers may be PRs; `/issues/{n}` covers both (merged PRs report closed).
    retain_blocking(candidates, |n| issue_is_blocking(host, owner, repo, n)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- parse_blockers_from_body tests ---

    #[test]
    fn test_parse_standard_format() {
        let body = "Some text\n\n**Blocked by:** #10, #20, #30\n\nMore text";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![10, 20, 30]);
    }

    #[test]
    fn test_parse_single_blocker() {
        let body = "**Blocked by:** #42";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![42]);
    }

    #[test]
    fn test_parse_empty_body() {
        let blockers = parse_blockers_from_body("");
        assert!(blockers.is_empty());
    }

    #[test]
    fn test_parse_no_marker() {
        let body = "This issue has no blockers listed";
        let blockers = parse_blockers_from_body(body);
        assert!(blockers.is_empty());
    }

    #[test]
    fn test_parse_marker_no_issues() {
        let body = "**Blocked by:** (none)";
        let blockers = parse_blockers_from_body(body);
        assert!(blockers.is_empty());
    }

    #[test]
    fn test_parse_cross_repo_skipped() {
        let body = "**Blocked by:** #10, owner/repo#123, #20";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![10, 20]);
    }

    #[test]
    fn test_parse_extra_whitespace() {
        let body = "**Blocked by:**   #5 ,  #15 , #25  ";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![5, 15, 25]);
    }

    #[test]
    fn test_parse_marker_at_end_of_body() {
        let body = "Description\n**Blocked by:** #99";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![99]);
    }

    #[test]
    fn test_parse_only_first_line_after_marker() {
        let body = "**Blocked by:** #1, #2\n#3, #4";
        let blockers = parse_blockers_from_body(body);
        assert_eq!(blockers, vec![1, 2]);
    }

    #[test]
    fn test_parse_no_hash_symbol() {
        let body = "**Blocked by:** 42";
        let blockers = parse_blockers_from_body(body);
        assert!(blockers.is_empty());
    }

    // --- parse_api_output tests ---

    #[test]
    fn test_api_success_with_blockers() {
        let result = parse_api_output(true, "[10, 20]", "", 1);
        assert_eq!(result, ApiResult::Supported(vec![10, 20]));
    }

    #[test]
    fn test_api_success_empty_list() {
        let result = parse_api_output(true, "[]", "", 1);
        assert_eq!(result, ApiResult::Supported(vec![]));
    }

    #[test]
    fn test_api_success_empty_stdout() {
        let result = parse_api_output(true, "", "", 1);
        assert_eq!(result, ApiResult::Supported(vec![]));
    }

    #[test]
    fn test_api_success_null() {
        let result = parse_api_output(true, "null", "", 1);
        assert_eq!(result, ApiResult::Supported(vec![]));
    }

    #[test]
    fn test_api_success_invalid_json() {
        let result = parse_api_output(true, "not json", "", 1);
        assert_eq!(result, ApiResult::Unavailable);
    }

    #[test]
    fn test_api_404_not_found() {
        let result = parse_api_output(false, "", "HTTP 404: Not Found", 1);
        assert_eq!(result, ApiResult::Unavailable);
    }

    #[test]
    fn test_api_403_forbidden() {
        let result = parse_api_output(false, "", "HTTP 403: Forbidden", 1);
        assert_eq!(result, ApiResult::Unavailable);
    }

    #[test]
    fn test_api_500_server_error() {
        let result = parse_api_output(false, "", "HTTP 500: Internal Server Error", 1);
        assert_eq!(result, ApiResult::Unavailable);
    }

    #[test]
    fn test_api_unknown_error() {
        let result = parse_api_output(false, "", "something unexpected", 1);
        assert_eq!(result, ApiResult::Unavailable);
    }

    // --- resolve_blockers tests (GHES fallback / E2E resolution logic) ---

    #[test]
    fn test_resolve_ghes_404_falls_back_to_body() {
        // GHES: API unavailable (404), body has blockers → body wins
        let body = "**Blocked by:** #10, #20";
        let result = resolve_blockers(body, None);
        assert_eq!(result, vec![10, 20]);
    }

    #[test]
    fn test_resolve_ghes_404_no_body_blockers() {
        // GHES: API unavailable, body has no blockers → unblocked
        let body = "Just a regular issue description";
        let result = resolve_blockers(body, None);
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_api_supported_overrides_body() {
        // github.com: API returns blockers, body also has blockers → API wins
        let body = "**Blocked by:** #10, #20";
        let result = resolve_blockers(body, Some(vec![30, 40]));
        assert_eq!(result, vec![30, 40]);
    }

    #[test]
    fn test_resolve_api_empty_overrides_body() {
        // github.com: API says unblocked, body says blocked → API wins (authoritative)
        let body = "**Blocked by:** #10, #20";
        let result = resolve_blockers(body, Some(vec![]));
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_api_supported_no_body() {
        // github.com: API returns blockers, no body text → API result used
        let body = "";
        let result = resolve_blockers(body, Some(vec![5]));
        assert_eq!(result, vec![5]);
    }

    #[test]
    fn test_resolve_both_empty() {
        // No blockers from either source → unblocked
        let body = "";
        let result = resolve_blockers(body, Some(vec![]));
        assert!(result.is_empty());
    }

    #[test]
    fn test_resolve_sources_never_combined() {
        // Body says #10, API says #20 → only API result returned, not union
        let body = "**Blocked by:** #10";
        let result = resolve_blockers(body, Some(vec![20]));
        assert_eq!(result, vec![20]);
        assert!(!result.contains(&10));
    }

    #[test]
    fn test_state_output_is_blocking() {
        assert!(!state_output_is_blocking(true, "closed\n"));
        assert!(state_output_is_blocking(true, "open\n"));
        assert!(state_output_is_blocking(true, ""));
        // Failed lookup (even if stdout says closed) keeps blocking
        assert!(state_output_is_blocking(false, "closed"));
        assert!(state_output_is_blocking(false, ""));
    }

    #[test]
    fn test_is_unexpected_state() {
        assert!(!is_unexpected_state("open\n"));
        assert!(!is_unexpected_state("closed"));
        assert!(is_unexpected_state(""));
        assert!(is_unexpected_state("null\n"));
        assert!(is_unexpected_state("weird"));
    }

    #[tokio::test]
    async fn test_retain_blocking_filters_and_keeps_order() {
        let out = retain_blocking(vec![1, 2, 3, 4], |n| async move { n % 2 == 0 }).await;
        assert_eq!(out, vec![2, 4]);
        let all_closed = retain_blocking(vec![1, 2], |_| async { false }).await;
        assert!(all_closed.is_empty());
    }

    // --- interpret_api_call tests ---

    #[test]
    fn test_interpret_spawn_failure_returns_none() {
        let result = interpret_api_call(Err("connection refused".to_string()), 42);
        assert!(result.is_none());
    }

    #[test]
    fn test_interpret_success_with_blockers() {
        let result = interpret_api_call(Ok((true, "[10, 20, 30]".to_string(), String::new())), 1);
        assert_eq!(result, Some(vec![10, 20, 30]));
    }

    #[test]
    fn test_interpret_success_empty_list() {
        let result = interpret_api_call(Ok((true, "[]".to_string(), String::new())), 1);
        assert_eq!(result, Some(vec![]));
    }

    #[test]
    fn test_interpret_success_empty_stdout() {
        let result = interpret_api_call(Ok((true, String::new(), String::new())), 1);
        assert_eq!(result, Some(vec![]));
    }

    #[test]
    fn test_interpret_404_returns_none() {
        let result = interpret_api_call(
            Ok((false, String::new(), "HTTP 404: Not Found".to_string())),
            1,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_interpret_403_returns_none() {
        let result = interpret_api_call(
            Ok((false, String::new(), "HTTP 403: Forbidden".to_string())),
            1,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_interpret_server_errors_return_none() {
        for stderr in [
            "HTTP 500: Internal Server Error",
            "HTTP 502: Bad Gateway",
            "HTTP 503: Service Unavailable",
        ] {
            let result = interpret_api_call(Ok((false, String::new(), stderr.to_string())), 42);
            assert!(result.is_none(), "Expected None for {stderr}");
        }
    }

    #[test]
    fn test_interpret_invalid_json_returns_none() {
        let result = interpret_api_call(Ok((true, "not valid json".to_string(), String::new())), 1);
        assert!(result.is_none());
    }

    #[test]
    fn test_interpret_null_stdout() {
        let result = interpret_api_call(Ok((true, "null".to_string(), String::new())), 1);
        assert_eq!(result, Some(vec![]));
    }

    // --- get_blockers end-to-end resolution via interpret_api_call + resolve_blockers ---

    #[test]
    fn test_end_to_end_api_supported_overrides_body() {
        let api_output = Ok((true, "[30]".to_string(), String::new()));
        let api_result = interpret_api_call(api_output, 1);
        let body = "**Blocked by:** #10, #20";
        let blockers = resolve_blockers(body, api_result);
        assert_eq!(blockers, vec![30]);
    }

    #[test]
    fn test_end_to_end_api_failure_falls_back_to_body() {
        let api_output = Ok((false, String::new(), "HTTP 404: Not Found".to_string()));
        let api_result = interpret_api_call(api_output, 1);
        let body = "**Blocked by:** #10, #20";
        let blockers = resolve_blockers(body, api_result);
        assert_eq!(blockers, vec![10, 20]);
    }

    #[test]
    fn test_end_to_end_spawn_failure_falls_back_to_body() {
        let api_output = Err("gh not found".to_string());
        let api_result = interpret_api_call(api_output, 1);
        let body = "**Blocked by:** #5";
        let blockers = resolve_blockers(body, api_result);
        assert_eq!(blockers, vec![5]);
    }

    #[test]
    fn test_end_to_end_api_empty_overrides_body() {
        let api_output = Ok((true, "[]".to_string(), String::new()));
        let api_result = interpret_api_call(api_output, 1);
        let body = "**Blocked by:** #10";
        let blockers = resolve_blockers(body, api_result);
        assert!(blockers.is_empty());
    }

    // --- Additional error code coverage ---

    #[test]
    fn test_api_502_bad_gateway() {
        let result = parse_api_output(false, "", "HTTP 502: Bad Gateway", 42);
        assert_eq!(result, ApiResult::Unavailable);
    }

    #[test]
    fn test_api_503_service_unavailable() {
        let result = parse_api_output(false, "", "HTTP 503: Service Unavailable", 42);
        assert_eq!(result, ApiResult::Unavailable);
    }

    // --- GHES end-to-end scenario tests ---
    // These test the full resolution path: API unavailable (None) → body parsing fallback.
    // See test_api_404_not_found for the parse_api_output → Unavailable mapping.

    #[test]
    fn test_ghes_blocked_issue_detected_via_body() {
        // GHES: API unavailable (404), body has blockers → body wins
        let body = "## Description\nImplement feature X\n\n**Blocked by:** #100, #200\n\n## Notes\nSome notes";
        let blockers = resolve_blockers(body, None);
        assert_eq!(blockers, vec![100, 200]);
    }

    #[test]
    fn test_ghes_unblocked_issue_passes() {
        // GHES: API unavailable, no body deps → unblocked
        let body = "## Description\nJust a regular issue";
        let blockers = resolve_blockers(body, None);
        assert!(blockers.is_empty());
    }

    #[test]
    fn test_server_error_falls_back_to_body_parsing() {
        // Exercise parse_api_output for each error code, then verify resolve_blockers
        // uses body parsing as fallback when the API is unavailable.
        let body = "**Blocked by:** #10";
        for (stderr, code) in [
            ("HTTP 403: Forbidden", 42),
            ("HTTP 500: Internal Server Error", 42),
            ("HTTP 502: Bad Gateway", 42),
            ("HTTP 503: Service Unavailable", 42),
        ] {
            let api_result = parse_api_output(false, "", stderr, code);
            assert_eq!(
                api_result,
                ApiResult::Unavailable,
                "Expected Unavailable for {stderr}"
            );
            let api_blockers = match api_result {
                ApiResult::Supported(v) => Some(v),
                ApiResult::Unavailable => None,
            };
            let blockers = resolve_blockers(body, api_blockers);
            assert_eq!(
                blockers,
                vec![10],
                "Body blockers should be respected on {stderr}"
            );
        }
    }

    // --- GraphQL blockedBy tests ---

    fn gql(nodes: &str, has_next: bool) -> String {
        format!(
            r#"{{"data":{{"repository":{{"issue":{{"blockedBy":{{"pageInfo":{{"hasNextPage":{has_next}}},"nodes":[{nodes}]}}}}}}}}}}"#
        )
    }

    #[test]
    fn test_graphql_filters_open_and_closed() {
        let out = gql(
            r#"{"number":1,"state":"OPEN"},{"number":2,"state":"CLOSED"},{"number":3,"state":"OPEN"}"#,
            false,
        );
        assert_eq!(
            parse_graphql_blockers("h", true, &out, "", 9),
            GraphqlBlockers::Open(vec![1, 3])
        );
    }

    #[test]
    fn test_graphql_all_closed_is_authoritative_empty() {
        let out = gql(r#"{"number":2,"state":"CLOSED"}"#, false);
        assert_eq!(
            parse_graphql_blockers("h", true, &out, "", 9),
            GraphqlBlockers::Open(vec![])
        );
    }

    #[test]
    fn test_graphql_has_next_page_needs_rest() {
        let out = gql(r#"{"number":1,"state":"OPEN"}"#, true);
        assert_eq!(
            parse_graphql_blockers("h", true, &out, "", 9),
            GraphqlBlockers::NeedsRest
        );
    }

    #[test]
    fn test_graphql_schema_error_is_unsupported() {
        let out = r#"{"errors":[{"message":"Field 'blockedBy' doesn't exist on type 'Issue'"}]}"#;
        assert_eq!(
            parse_graphql_blockers("h", true, out, "", 9),
            GraphqlBlockers::Unsupported
        );
        assert_eq!(
            parse_graphql_blockers("h", false, out, "gh: Field 'blockedBy' doesn't exist", 9),
            GraphqlBlockers::Unsupported
        );
    }

    #[test]
    fn test_graphql_endpoint_unavailable_is_unsupported() {
        assert_eq!(
            parse_graphql_blockers("ghes.example.com", false, "", "gh: Not Found (HTTP 404)", 9),
            GraphqlBlockers::Unsupported
        );
        // github.com always has GraphQL: a 404 there is not cached.
        assert_eq!(
            parse_graphql_blockers("github.com", false, "", "gh: Not Found (HTTP 404)", 9),
            GraphqlBlockers::Failed
        );
    }

    #[test]
    fn test_graphql_rate_limit_and_other_errors_fail_without_rest() {
        assert_eq!(
            parse_graphql_blockers("h", false, "", "API rate limit exceeded", 9),
            GraphqlBlockers::Failed
        );
        assert_eq!(
            parse_graphql_blockers("h", false, "", "HTTP 500 boom", 9),
            GraphqlBlockers::Failed
        );
        assert_eq!(
            parse_graphql_blockers("h", true, "not json", "", 9),
            GraphqlBlockers::Failed
        );
        assert_eq!(
            parse_graphql_blockers(
                "h",
                true,
                r#"{"data":{"repository":{"issue":null}}}"#,
                "",
                9
            ),
            GraphqlBlockers::Failed
        );
    }

    #[test]
    fn test_unsupported_host_cache() {
        let host = "ghes-cache-test.example.com";
        assert!(!blocked_by_unsupported(host));
        mark_blocked_by_unsupported(host);
        assert!(blocked_by_unsupported(host));
        assert!(!blocked_by_unsupported("other.example.com"));
    }

    #[test]
    fn test_graphql_rate_limited_in_200_is_failed_not_unsupported() {
        let out = r#"{"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded for blockedBy"}]}"#;
        assert_eq!(
            parse_graphql_blockers("h", true, out, "", 9),
            GraphqlBlockers::Failed
        );
    }

    #[test]
    fn test_api_paginated_output_concatenates_pages() {
        assert_eq!(
            parse_api_output(true, "[1,2]\n[]\n[3]\n", "", 9),
            ApiResult::Supported(vec![1, 2, 3])
        );
    }

    #[test]
    fn test_api_paginated_output_bad_page_is_unavailable() {
        assert_eq!(
            parse_api_output(true, "[1]\nnot json", "", 9),
            ApiResult::Unavailable
        );
    }

    #[test]
    fn test_graphql_missing_nodes_is_failed_not_empty() {
        let out = r#"{"data":{"repository":{"issue":{"blockedBy":{"pageInfo":{"hasNextPage":false},"nodes":null}}}}}"#;
        assert_eq!(
            parse_graphql_blockers("h", true, out, "", 9),
            GraphqlBlockers::Failed
        );
    }
}
