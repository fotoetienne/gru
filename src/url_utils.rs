use crate::config::HostRegistry;
use crate::git;
use crate::github;
use anyhow::{Context, Result};

/// The type of resource referenced in a GitHub URL
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GitHubResourceType {
    Issue,
    Pull,
}

/// Parsed components of a GitHub URL
#[derive(Debug, Clone)]
pub(crate) struct GitHubUrl {
    /// GitHub hostname (e.g., "github.com" or "ghe.example.com")
    pub(crate) host: String,
    pub(crate) owner: String,
    pub(crate) repo: String,
    pub(crate) resource_type: GitHubResourceType,
    pub(crate) number: u32,
}

/// Cleans a URL by stripping query parameters, fragments, and trailing slashes.
fn clean_url(url: &str) -> &str {
    url.split('?')
        .next()
        .unwrap()
        .split('#')
        .next()
        .unwrap()
        .trim_end_matches('/')
}

/// Parses a GitHub issue or PR URL into its components.
///
/// Matches against every API host and every configured web UI host in
/// `host_registry`. When the URL uses a web UI host (e.g. the Netflix pattern
/// where `git.netflix.net` is the API host and `github.netflix.net` is the web
/// UI host), the returned `GitHubUrl::host` is the canonical API host so
/// subsequent `gh` CLI calls target the correct endpoint.
///
/// Handles URLs like:
/// - `https://github.com/owner/repo/issues/42`
/// - `https://github.com/owner/repo/pull/42`
/// - `http://<configured-host>/owner/repo/issues/42`
/// - `https://<configured-host>:8443/owner/repo/issues/42` (explicit port)
/// - `https://<configured-web-url-host>/owner/repo/issues/42`
/// - URLs with query params, fragments, and trailing slashes
///
/// Both `http://` and `https://` schemes are accepted, matching
/// [`crate::config::GhHostConfig::web_url`] validation. SSH-style URLs
/// (`git@host:...`) are rejected since they're remote URLs, not web URLs.
///
/// Returns `None` if the URL is not a valid GitHub issue/PR URL.
pub(crate) fn parse_github_url(url: &str, host_registry: &HostRegistry) -> Option<GitHubUrl> {
    let mut parsed = parse_github_resource_url(url)?;
    parsed.host = host_registry.canonical_host(&parsed.host)?;
    Some(parsed)
}

fn parse_github_resource_url(url: &str) -> Option<GitHubUrl> {
    let parts = git::split_github_url(clean_url(url))?;
    if !matches!(
        parts.scheme,
        git::GitUrlScheme::Https | git::GitUrlScheme::Http
    ) {
        return None;
    }

    // Expect exactly `/owner/repo/(issues|pull)/<num>`
    let path = parts.rest.strip_prefix('/')?;
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() != 4 {
        return None;
    }
    let (owner, repo, resource_type_str, number_str) =
        (segments[0], segments[1], segments[2], segments[3]);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let resource_type = match resource_type_str {
        "issues" => GitHubResourceType::Issue,
        "pull" => GitHubResourceType::Pull,
        _ => return None,
    };
    let number = number_str.parse::<u32>().ok()?;

    Some(GitHubUrl {
        host: parts.host.to_string(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        resource_type,
        number,
    })
}

/// Escapes a string for use inside a TOML basic string literal.
///
/// TOML basic strings require `\` and `"` to be escaped. Hostnames produced by
/// `split_github_url` are unlikely to contain either, but defending against
/// malformed input keeps the emitted snippet syntactically valid.
fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// If `input` looks like an HTTP(S) URL with an unrecognized host, returns a
/// targeted error message naming the host and suggesting a `[github_hosts.*]`
/// config entry. Returns `None` for non-URL input or URLs whose host is
/// already recognized (caller should emit the generic error in that case).
fn unrecognized_host_error(input: &str, host_registry: &HostRegistry) -> Option<String> {
    let cleaned = clean_url(input);
    let parts = git::split_github_url(cleaned)?;
    if !matches!(
        parts.scheme,
        git::GitUrlScheme::Https | git::GitUrlScheme::Http
    ) {
        return None;
    }
    if host_registry.canonical_host(parts.host).is_some() {
        return None;
    }
    let host = parts.host;
    let host_value = toml_escape(host);
    Some(format!(
        "Unrecognized GitHub host '{host}'.\n\
         Add it to ~/.gru/config.toml:\n\
         \n    [github_hosts.myhost]\n    host = \"{host_value}\"\n\
         \n\
         Then retry with the original URL."
    ))
}

/// Extracts owner, repo, host, and issue number from an issue argument.
///
/// Supports both plain issue numbers (auto-detects from current directory) and GitHub URLs.
/// `host_registry` defines all recognized hosts. The returned `host` is always
/// the canonical API host, even when a URL used a configured web UI host.
/// Returns `(owner, repo, issue_number, host)`.
pub(crate) async fn parse_issue_info(
    issue: &str,
    host_registry: &HostRegistry,
) -> Result<(String, String, String, String)> {
    // Check if it's a plain number
    if let Ok(num) = issue.parse::<u32>() {
        // Auto-detect repository from current directory
        git::detect_git_repo()
            .await
            .context("Failed to detect git repository")?;

        let remote_url = git::get_github_remote(host_registry)
            .await
            .context("Failed to get GitHub remote")?;

        let (host, owner, repo) = git::parse_github_remote(&remote_url, host_registry)
            .context("Failed to parse GitHub remote URL")?;
        github::record_gh_endpoint_from_remote(&remote_url, host_registry);

        return Ok((owner, repo, num.to_string(), host));
    }

    // Try parsing as a GitHub URL
    if let Some(parsed) = parse_github_url(issue, host_registry) {
        if parsed.resource_type == GitHubResourceType::Issue {
            github::record_gh_endpoint_from_web_url(issue, host_registry);
            return Ok((
                parsed.owner,
                parsed.repo,
                parsed.number.to_string(),
                parsed.host,
            ));
        }
        // Parsed successfully but wrong resource type (e.g., PR URL given for issue command)
        anyhow::bail!(
            "Expected a GitHub issue URL, but got a pull request URL.\n\
             Did you mean to use `gru review` instead?"
        );
    }

    if let Some(msg) = unrecognized_host_error(issue, host_registry) {
        anyhow::bail!("{}", msg);
    }

    anyhow::bail!(
        "Invalid issue format. Expected: <number> or <github-url>\n\
         Examples:\n\
         - gru do 42\n\
         - gru do https://github.com/owner/repo/issues/42"
    );
}

/// Builds the argument list for `gh pr view` to fetch PR metadata.
///
/// When `repo` is `Some`, includes `--repo owner/repo` so the command targets the
/// correct repository regardless of the current working directory.
fn build_pr_view_args(pr_num: &str, repo: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "pr".to_string(),
        "view".to_string(),
        pr_num.to_string(),
        "--json".to_string(),
        "headRefName,headRepository,headRepositoryOwner,url".to_string(),
    ];
    if let Some(repo) = repo {
        args.push("--repo".to_string());
        args.push(repo.to_string());
    }
    args
}

/// PR metadata resolved by [`parse_pr_info`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrInfo {
    /// Head repository owner (where the branch lives; differs from
    /// `base_owner` for fork PRs).
    pub(crate) owner: String,
    /// Head repository name.
    pub(crate) repo: String,
    pub(crate) pr_num: String,
    /// Head branch name.
    pub(crate) branch: String,
    /// Canonical API host.
    pub(crate) host: String,
    /// Owner of the repository the PR was opened against.
    pub(crate) base_owner: String,
    /// Name of the repository the PR was opened against.
    pub(crate) base_repo: String,
    /// Web URL of the pull request in the base repository.
    pub(crate) url: String,
}

/// Extracts owner, repo, PR number, and branch name from a PR argument.
///
/// Supports both plain PR numbers and GitHub URLs.
/// `host_registry` defines all recognized hosts. The returned `host` is always
/// the canonical API host, even when a URL used a configured web UI host.
/// For plain numbers, fetches metadata from GitHub to get branch info.
/// `owner`/`repo` in the result are the head repository; `base_owner`/
/// `base_repo` are the repository the PR targets.
pub(crate) async fn parse_pr_info(pr: &str, host_registry: &HostRegistry) -> Result<PrInfo> {
    // Extract PR number, gh command, and optional repo qualifier
    let (pr_num, detected_host, repo_flag) = if pr.parse::<u32>().is_ok() {
        // Plain number: detect repo from current directory to pick gh vs ghe
        git::detect_git_repo()
            .await
            .context("Failed to detect git repository")?;
        let remote_url = git::get_github_remote(host_registry)
            .await
            .context("Failed to get GitHub remote")?;
        let (host, _, _) = git::parse_github_remote(&remote_url, host_registry)
            .context("Failed to parse GitHub remote URL")?;
        github::record_gh_endpoint_from_remote(&remote_url, host_registry);
        (pr.to_string(), host, None)
    } else if let Some(parsed) = parse_github_url(pr, host_registry) {
        if parsed.resource_type != GitHubResourceType::Pull {
            // Parsed successfully but wrong resource type (e.g., issue URL given for review command)
            anyhow::bail!(
                "Expected a GitHub pull request URL, but got an issue URL.\n\
                 Did you mean to use `gru do` instead?"
            );
        }
        github::record_gh_endpoint_from_web_url(pr, host_registry);
        let repo_full = github::repo_slug(&parsed.owner, &parsed.repo);
        (parsed.number.to_string(), parsed.host, Some(repo_full))
    } else if let Some(msg) = unrecognized_host_error(pr, host_registry) {
        anyhow::bail!("{}", msg);
    } else {
        anyhow::bail!(
            "Invalid PR format. Expected: <number> or <github-url>\n\
             Examples:\n\
             - gru review 42\n\
             - gru review https://github.com/owner/repo/pull/42"
        );
    };

    // Fetch PR metadata from GitHub to get branch and repo info
    let args = build_pr_view_args(&pr_num, repo_flag.as_deref());
    let output = github::gh_cli_command(&detected_host)
        .args(&args)
        .output()
        .await
        .context("Failed to execute gh pr view")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to fetch PR metadata: {}", stderr);
    }

    let json: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout))
        .context("Failed to parse PR metadata JSON")?;

    parse_pr_metadata(&json, &pr_num, &detected_host, host_registry)
}

fn parse_pr_metadata(
    json: &serde_json::Value,
    pr_num: &str,
    host: &str,
    host_registry: &HostRegistry,
) -> Result<PrInfo> {
    let url = json["url"].as_str().context("Missing URL in PR metadata")?;
    let base =
        parse_github_resource_url(url).context("Invalid base repository URL in PR metadata")?;
    // The selected API host's CLI response can use a separate web hostname.
    let canonical_host = host_registry.canonical_host(&base.host);
    anyhow::ensure!(
        base.resource_type == GitHubResourceType::Pull
            && Some(base.number) == pr_num.parse().ok()
            && canonical_host.as_deref().unwrap_or(host) == host,
        "PR metadata URL does not match the requested pull request"
    );

    let branch = json["headRefName"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("Missing branch name in PR metadata")?;
    let head_repo = json["headRepository"]["name"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("Missing head repository name in PR metadata")?;
    let head_owner = json["headRepositoryOwner"]["login"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("Missing head repository owner in PR metadata")?;

    Ok(PrInfo {
        owner: head_owner.to_string(),
        repo: head_repo.to_string(),
        pr_num: pr_num.to_string(),
        branch: branch.to_string(),
        host: host.to_string(),
        base_owner: base.owner,
        base_repo: base.repo,
        url: url.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GhHostConfig, LabConfig};

    fn default_hosts() -> HostRegistry {
        HostRegistry::from_config(&LabConfig::default())
    }

    fn hosts_with_ghe() -> HostRegistry {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.netflix.net".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        HostRegistry::from_config(&config)
    }

    fn hosts_with_web_url() -> HostRegistry {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "netflix".to_string(),
            GhHostConfig {
                host: "git.netflix.net".to_string(),
                web_url: Some("https://github.netflix.net".to_string()),
                ..Default::default()
            },
        );
        HostRegistry::from_config(&config)
    }

    // --- toml_escape tests ---

    #[test]
    fn test_toml_escape_passthrough() {
        assert_eq!(toml_escape("ghe.example.com"), "ghe.example.com");
    }

    #[test]
    fn test_toml_escape_backslash_and_quote() {
        assert_eq!(toml_escape(r#"a\b"c"#), r#"a\\b\"c"#);
    }

    // --- parse_github_url tests ---

    #[test]
    fn test_parse_github_url_issue() {
        let result = parse_github_url(
            "https://github.com/fotoetienne/gru/issues/42",
            &default_hosts(),
        )
        .unwrap();
        assert_eq!(result.host, "github.com");
        assert_eq!(result.owner, "fotoetienne");
        assert_eq!(result.repo, "gru");
        assert_eq!(result.resource_type, GitHubResourceType::Issue);
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_ghe_issue() {
        let result = parse_github_url(
            "https://ghe.netflix.net/netflix/some-service/issues/99",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.host, "ghe.netflix.net");
        assert_eq!(result.owner, "netflix");
        assert_eq!(result.repo, "some-service");
        assert_eq!(result.resource_type, GitHubResourceType::Issue);
        assert_eq!(result.number, 99);
    }

    #[test]
    fn test_parse_github_url_ghe_pull() {
        let result = parse_github_url(
            "https://ghe.netflix.net/netflix/some-service/pull/10",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.host, "ghe.netflix.net");
        assert_eq!(result.owner, "netflix");
        assert_eq!(result.repo, "some-service");
        assert_eq!(result.resource_type, GitHubResourceType::Pull);
        assert_eq!(result.number, 10);
    }

    #[test]
    fn test_parse_github_url_ghe_not_recognized_without_config() {
        // GHE URLs should NOT parse if the host isn't configured
        assert!(parse_github_url(
            "https://ghe.netflix.net/netflix/some-service/issues/99",
            &default_hosts(),
        )
        .is_none());
    }

    #[test]
    fn test_parse_github_url_pull() {
        let result = parse_github_url(
            "https://github.com/owner/repo-name/pull/123",
            &default_hosts(),
        )
        .unwrap();
        assert_eq!(result.owner, "owner");
        assert_eq!(result.repo, "repo-name");
        assert_eq!(result.resource_type, GitHubResourceType::Pull);
        assert_eq!(result.number, 123);
    }

    #[test]
    fn test_parse_github_url_strips_query_params() {
        let result = parse_github_url(
            "https://github.com/owner/repo/issues/42?foo=bar",
            &default_hosts(),
        )
        .unwrap();
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_strips_fragments() {
        let result = parse_github_url(
            "https://github.com/owner/repo/issues/42#comment-123",
            &default_hosts(),
        )
        .unwrap();
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_strips_trailing_slash() {
        let result =
            parse_github_url("https://github.com/owner/repo/pull/42/", &default_hosts()).unwrap();
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_combined_edge_cases() {
        let result = parse_github_url(
            "https://github.com/owner/repo/issues/42/?foo=bar#comment",
            &default_hosts(),
        )
        .unwrap();
        assert_eq!(result.owner, "owner");
        assert_eq!(result.repo, "repo");
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_rejects_non_github() {
        assert!(parse_github_url("https://example.com/issues/42", &default_hosts()).is_none());
    }

    #[test]
    fn test_parse_github_url_accepts_http_scheme() {
        // parse_github_url accepts both http:// and https:// to match
        // what validate_web_url allows for GhHostConfig::web_url.
        let result =
            parse_github_url("http://github.com/owner/repo/issues/42", &default_hosts()).unwrap();
        assert_eq!(result.host, "github.com");
        assert_eq!(result.owner, "owner");
        assert_eq!(result.repo, "repo");
        assert_eq!(result.resource_type, GitHubResourceType::Issue);
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_accepts_explicit_port() {
        // Users on self-hosted GHE sometimes have a custom port on the URL.
        let result = parse_github_url(
            "https://ghe.netflix.net:8443/netflix/some-service/issues/99",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.host, "ghe.netflix.net");
        assert_eq!(result.owner, "netflix");
        assert_eq!(result.repo, "some-service");
        assert_eq!(result.number, 99);
    }

    #[test]
    fn test_parse_github_url_rejects_ssh() {
        // SSH-style URLs are git remote URLs, not web URLs — not accepted.
        assert!(
            parse_github_url("git@github.com:owner/repo/issues/42", &default_hosts()).is_none()
        );
    }

    #[test]
    fn test_parse_github_url_rejects_empty_owner() {
        assert!(parse_github_url("https://github.com//repo/issues/42", &default_hosts()).is_none());
    }

    #[test]
    fn test_parse_github_url_rejects_empty_repo() {
        assert!(
            parse_github_url("https://github.com/owner//issues/42", &default_hosts()).is_none()
        );
    }

    #[test]
    fn test_parse_github_url_rejects_missing_number() {
        assert!(
            parse_github_url("https://github.com/owner/repo/issues/", &default_hosts()).is_none()
        );
    }

    #[test]
    fn test_parse_github_url_rejects_non_numeric_number() {
        assert!(
            parse_github_url("https://github.com/owner/repo/issues/abc", &default_hosts())
                .is_none()
        );
    }

    #[test]
    fn test_parse_github_url_rejects_unknown_resource_type() {
        assert!(
            parse_github_url("https://github.com/owner/repo/wiki/42", &default_hosts()).is_none()
        );
    }

    #[test]
    fn test_parse_github_url_rejects_incomplete_path() {
        assert!(parse_github_url("https://github.com/owner/repo", &default_hosts()).is_none());
        assert!(parse_github_url("https://github.com/owner", &default_hosts()).is_none());
        assert!(parse_github_url("https://github.com/issues/", &default_hosts()).is_none());
    }

    // --- parse_issue_info tests (URL paths only; plain numbers need git context) ---

    #[tokio::test]
    async fn test_parse_issue_info_ported_url_keeps_identity_portless() {
        // A host no other test uses: the endpoint table is process-wide.
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ported-do.ghe.test".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        let registry = HostRegistry::from_config(&config);

        let (owner, repo, num, host) = parse_issue_info(
            "https://ported-do.ghe.test:8443/owner/repo/issues/42",
            &registry,
        )
        .await
        .unwrap();
        assert_eq!(
            (owner.as_str(), repo.as_str(), num.as_str()),
            ("owner", "repo", "42")
        );
        // Identity stays portless; the reachable endpoint keeps the port.
        assert_eq!(host, "ported-do.ghe.test");
        assert_eq!(github::gh_endpoint(&host), "ported-do.ghe.test:8443");
    }

    #[tokio::test]
    async fn test_parse_issue_info_with_url() {
        let result = parse_issue_info(
            "https://github.com/fotoetienne/gru/issues/42",
            &default_hosts(),
        )
        .await
        .unwrap();
        assert_eq!(result.0, "fotoetienne");
        assert_eq!(result.1, "gru");
        assert_eq!(result.2, "42");
        assert_eq!(result.3, "github.com");
    }

    #[tokio::test]
    async fn test_parse_issue_info_url_normalizes_number() {
        // Leading zeros are normalized by parsing through u32
        let result = parse_issue_info("https://github.com/owner/repo/issues/042", &default_hosts())
            .await
            .unwrap();
        assert_eq!(result.2, "42");
    }

    #[tokio::test]
    async fn test_parse_issue_info_with_url_and_query_params() {
        let result = parse_issue_info(
            "https://github.com/owner/repo/issues/123?foo=bar",
            &default_hosts(),
        )
        .await
        .unwrap();
        assert_eq!(result.0, "owner");
        assert_eq!(result.1, "repo");
        assert_eq!(result.2, "123");
    }

    #[tokio::test]
    async fn test_parse_issue_info_rejects_invalid() {
        let hosts = default_hosts();
        assert!(parse_issue_info("not-a-number", &hosts).await.is_err());
        assert!(parse_issue_info("", &hosts).await.is_err());
        assert!(parse_issue_info("-42", &hosts).await.is_err());
    }

    #[tokio::test]
    async fn test_parse_issue_info_unrecognized_host_url() {
        let err = parse_issue_info(
            "https://ghe.example.com/org/repo/issues/42",
            &default_hosts(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Unrecognized GitHub host 'ghe.example.com'"),
            "Expected unrecognized host error, got: {}",
            msg
        );
        assert!(
            msg.contains("[github_hosts."),
            "Expected TOML snippet, got: {}",
            msg
        );
        assert!(
            msg.contains("host = \"ghe.example.com\""),
            "Expected host line in TOML snippet, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_parse_issue_info_malformed_path_on_recognized_host_uses_generic_error() {
        // Recognized host but malformed path → generic "Invalid issue format" error.
        let err = parse_issue_info("https://github.com/owner/repo/wiki/42", &default_hosts())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid issue format"),
            "Expected generic invalid format error, got: {}",
            msg
        );
        assert!(
            !msg.contains("Unrecognized GitHub host"),
            "Should not emit unrecognized host error for known host, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_parse_issue_info_non_url_uses_generic_error() {
        let err = parse_issue_info("not-a-number", &default_hosts())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid issue format"),
            "Expected generic error for non-URL input, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_parse_issue_info_unrecognized_host_with_port() {
        // Port should be stripped before registry lookup; error still names the bare host.
        let err = parse_issue_info(
            "https://ghe.example.com:8443/org/repo/issues/42",
            &default_hosts(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Unrecognized GitHub host 'ghe.example.com'"),
            "Expected unrecognized host error (port stripped), got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_parse_pr_info_unrecognized_host_url() {
        let err = parse_pr_info("https://ghe.example.com/org/repo/pull/42", &default_hosts())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Unrecognized GitHub host 'ghe.example.com'"),
            "Expected unrecognized host error, got: {}",
            msg
        );
        assert!(
            msg.contains("host = \"ghe.example.com\""),
            "Expected TOML snippet, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_parse_issue_info_rejects_pr_url_with_specific_message() {
        let err = parse_issue_info("https://github.com/owner/repo/pull/42", &default_hosts())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("pull request URL"),
            "Expected specific error for PR URL given to issue parser, got: {}",
            msg
        );
    }

    // --- build_pr_view_args tests ---

    #[test]
    fn test_build_pr_view_args_without_repo() {
        let args = build_pr_view_args("42", None);
        assert_eq!(
            args,
            [
                "pr",
                "view",
                "42",
                "--json",
                "headRefName,headRepository,headRepositoryOwner,url"
            ]
        );
        assert!(!args.contains(&"--repo".to_string()));
    }

    #[test]
    fn test_build_pr_view_args_with_repo() {
        let args = build_pr_view_args("99", Some("fotoetienne/gru"));
        assert!(args.contains(&"--repo".to_string()));
        assert!(args.contains(&"fotoetienne/gru".to_string()));
        // --repo should come after the base args
        let repo_idx = args.iter().position(|a| a == "--repo").unwrap();
        assert_eq!(args[repo_idx + 1], "fotoetienne/gru");
    }

    #[test]
    fn test_parse_pr_metadata_keeps_fork_separate_from_base() {
        let mut metadata = serde_json::json!({
            "url": "https://github.com/upstream/project/pull/42",
            "headRefName": "review/branch",
            "headRepository": { "name": "renamed-project" },
            "headRepositoryOwner": { "login": "contributor" }
        });
        let info = parse_pr_metadata(&metadata, "42", "github.com", &default_hosts()).unwrap();
        assert_eq!(
            (info.base_owner.as_str(), info.base_repo.as_str()),
            ("upstream", "project")
        );
        assert_eq!(
            (info.owner.as_str(), info.repo.as_str()),
            ("contributor", "renamed-project")
        );
        assert_eq!(info.branch, "review/branch");
        assert_eq!(info.pr_num, "42");
        assert_eq!(info.url, "https://github.com/upstream/project/pull/42");
        assert!(parse_pr_metadata(&metadata, "43", "github.com", &default_hosts()).is_err());
        for invalid_url in ["https://github.com/upstream/project/issues/42", "not a url"] {
            metadata["url"] = serde_json::json!(invalid_url);
            assert!(parse_pr_metadata(&metadata, "42", "github.com", &default_hosts()).is_err());
        }
    }

    #[test]
    fn test_parse_pr_metadata_accepts_same_repository_and_rejects_missing_head() {
        let mut metadata = serde_json::json!({
            "url": "https://github.com/upstream/project/pull/42",
            "headRefName": "feature",
            "headRepository": { "name": "project" },
            "headRepositoryOwner": { "login": "upstream" }
        });
        let info = parse_pr_metadata(&metadata, "42", "github.com", &default_hosts()).unwrap();
        assert_eq!(info.owner, info.base_owner);
        assert_eq!(info.repo, info.base_repo);
        metadata["headRepository"] = serde_json::Value::Null;
        assert!(parse_pr_metadata(&metadata, "42", "github.com", &default_hosts()).is_err());
    }

    #[test]
    fn test_parse_pr_metadata_accepts_unregistered_ghe_web_host() {
        let hosts = hosts_with_ghe();
        let url = "https://github.netflix.net/corp/service/pull/42";
        let mut metadata = serde_json::json!({
            "url": url,
            "headRefName": "review/branch",
            "headRepository": { "name": "service-fork" },
            "headRepositoryOwner": { "login": "contributor" }
        });

        let info = parse_pr_metadata(&metadata, "42", "ghe.netflix.net", &hosts).unwrap();
        assert_eq!(
            (info.base_owner.as_str(), info.base_repo.as_str()),
            ("corp", "service")
        );
        assert_eq!(info.host, "ghe.netflix.net");
        assert_eq!(info.url, url);
        assert!(parse_github_url(url, &hosts).is_none());

        metadata["url"] = serde_json::json!("https://github.com/corp/service/pull/42");
        assert!(parse_pr_metadata(&metadata, "42", "ghe.netflix.net", &hosts).is_err());
    }

    // --- parse_pr_info validation tests (only format validation; gh calls need network) ---

    #[tokio::test]
    async fn test_parse_pr_info_rejects_invalid() {
        let hosts = default_hosts();
        assert!(parse_pr_info("not-a-number", &hosts).await.is_err());
        assert!(parse_pr_info("", &hosts).await.is_err());
        assert!(parse_pr_info("-42", &hosts).await.is_err());
    }

    #[tokio::test]
    async fn test_parse_pr_info_rejects_issue_url_with_specific_message() {
        let err = parse_pr_info("https://github.com/owner/repo/issues/42", &default_hosts())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("issue URL"),
            "Expected specific error for issue URL given to PR parser, got: {}",
            msg
        );
    }

    // --- web_url → API host mapping tests ---

    #[test]
    fn test_parse_github_url_web_url_issue_maps_to_api_host() {
        // URL using the configured web UI hostname is accepted, and the
        // returned host is the canonical API host.
        let result = parse_github_url(
            "https://github.netflix.net/corp/service/issues/42",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.host, "git.netflix.net");
        assert_eq!(result.owner, "corp");
        assert_eq!(result.repo, "service");
        assert_eq!(result.resource_type, GitHubResourceType::Issue);
        assert_eq!(result.number, 42);
    }

    #[test]
    fn test_parse_github_url_web_url_pull_maps_to_api_host() {
        let result = parse_github_url(
            "https://github.netflix.net/corp/service/pull/99",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.host, "git.netflix.net");
        assert_eq!(result.resource_type, GitHubResourceType::Pull);
        assert_eq!(result.number, 99);
    }

    #[test]
    fn test_parse_github_url_api_host_still_works_with_web_url_config() {
        // The API host continues to parse correctly when web_url is also configured.
        let result = parse_github_url(
            "https://git.netflix.net/corp/service/issues/7",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.host, "git.netflix.net");
        assert_eq!(result.number, 7);
    }

    #[tokio::test]
    async fn test_parse_issue_info_web_url_returns_api_host() {
        // End-to-end: web UI URL resolves to API host for subsequent gh CLI calls.
        let (owner, repo, num, host) = parse_issue_info(
            "https://github.netflix.net/corp/service/issues/2612",
            &hosts_with_web_url(),
        )
        .await
        .unwrap();
        assert_eq!(owner, "corp");
        assert_eq!(repo, "service");
        assert_eq!(num, "2612");
        assert_eq!(host, "git.netflix.net");
    }

    #[tokio::test]
    async fn test_parse_pr_info_rejects_issue_url_on_web_url_host() {
        // Issue URL via web UI hostname is recognized (rejected for being a PR
        // parser, not for being unrecognized). The error message references the
        // issue URL type — confirming parsing succeeded before type validation.
        let err = parse_pr_info(
            "https://github.netflix.net/corp/service/issues/42",
            &hosts_with_web_url(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("issue URL"),
            "Expected specific error for issue URL given to PR parser, got: {}",
            msg
        );
    }
}
