use anyhow::{Context, Result};

use crate::config::HostRegistry;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tokio::process::Command;

/// Default branch names to try when creating new worktrees, in priority order.
///
/// Bare repositories may store branches either:
/// - Directly (e.g., "main") - newer repos cloned with --bare
/// - With remote prefix (e.g., "origin/main") - repos with mirror-style refspec
///
/// We try both patterns to handle existing repos with different configurations.
const DEFAULT_BRANCHES: &[&str] = &["main", "origin/main", "master", "origin/master"];

/// Holds temporary resources needed for authenticated git commands.
///
/// The `GIT_ASKPASS` script file must outlive the git `Command` execution.
/// Keep this struct alive until the command completes.
struct AuthenticatedGitCommand {
    cmd: Command,
    /// Temp file for the GIT_ASKPASS script. Must remain alive while cmd runs.
    _askpass_file: Option<NamedTempFile>,
}

/// Creates a git `Command` pre-configured with `GIT_ASKPASS` authentication.
///
/// If a token is provided, creates a temporary script that outputs the token on
/// stdout. Git invokes this script when it needs credentials, so the token never
/// appears in command-line arguments (visible in `/proc/*/cmdline`) or git error
/// messages. The token is passed via `GRU_ASKPASS_TOKEN` env var to the child
/// process, which is visible in `/proc/*/environ` (same-uid only) — standard
/// practice for passing secrets to subprocesses.
///
/// The returned `AuthenticatedGitCommand` must be kept alive until the command
/// finishes so the temporary askpass script file is not deleted prematurely.
fn git_command_with_auth(token: Option<&str>) -> Result<AuthenticatedGitCommand> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let mut cmd = Command::new("git");
    // Always disable interactive prompts for non-interactive operation
    cmd.env("GIT_TERMINAL_PROMPT", "0");

    let askpass_file = if let Some(token) = token {
        // Write a script that reads the token from an env var, keeping
        // the token out of the file content entirely.
        let mut file = NamedTempFile::new().context("Failed to create GIT_ASKPASS temp file")?;
        writeln!(
            file,
            "#!/bin/sh\ncase \"$1\" in\n*assword*) printf '%s\\n' \"$GRU_ASKPASS_TOKEN\" ;;\n*) echo x-access-token ;;\nesac"
        )
            .context("Failed to write GIT_ASKPASS script")?;
        file.flush().context("Failed to flush GIT_ASKPASS script")?;

        // Make the script executable
        #[cfg(unix)]
        {
            let metadata = file
                .as_file()
                .metadata()
                .context("Failed to read GIT_ASKPASS file metadata")?;
            let mut perms = metadata.permissions();
            perms.set_mode(0o700);
            file.as_file()
                .set_permissions(perms)
                .context("Failed to set GIT_ASKPASS file permissions")?;
        }

        cmd.env("GIT_ASKPASS", file.path());
        // Pass the token via env var so it never appears in the script file
        cmd.env("GRU_ASKPASS_TOKEN", token);
        Some(file)
    } else {
        None
    };

    Ok(AuthenticatedGitCommand {
        cmd,
        _askpass_file: askpass_file,
    })
}

/// Redacts credential-related content from git error output.
///
/// Strips any `credential.helper` configuration values from stderr to prevent
/// accidental credential exposure in logs or error messages.
fn redact_credentials(stderr: &str) -> String {
    let mut result = String::with_capacity(stderr.len());
    for line in stderr.lines() {
        if !result.is_empty() {
            result.push('\n');
        }
        // Redact credential.helper values that may appear in verbose git output
        if let Some(idx) = line.find("credential.helper") {
            result.push_str(&line[..idx]);
            result.push_str("credential.helper=<REDACTED>");
        } else {
            result.push_str(line);
        }
    }
    result
}

/// Parses the default branch ref from `git ls-remote --symref origin HEAD` output.
///
/// Expected first line shape: `ref: refs/heads/<branch>\tHEAD`.
/// Returns the full `refs/heads/<branch>` ref, or `None` if the remote HEAD is
/// detached, absent, or points outside `refs/heads/` (e.g., tags) — writing a
/// bogus target into `refs/remotes/origin/HEAD` would corrupt the ref.
fn parse_symref_head(output: &str) -> Option<String> {
    const HEADS_PREFIX: &str = "refs/heads/";
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("ref:") else {
            continue;
        };
        let rest = rest.trim_start();
        let target = rest
            .split_once(|c: char| c.is_whitespace())
            .map(|(t, _)| t)
            .unwrap_or(rest);
        if target.starts_with(HEADS_PREFIX) && target.len() > HEADS_PREFIX.len() {
            return Some(target.to_string());
        }
    }
    None
}

/// Detects if the current directory is within a git repository
/// Returns the root path of the git repository
pub(crate) async fn detect_git_repo() -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()
        .await
        .context("Failed to execute git rev-parse")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "Not in a git repository. Run from within a git repository or provide the full GitHub URL.\n{}",
            stderr.trim()
        );
    }

    let path_str = String::from_utf8(output.stdout)
        .context("Git output is not valid UTF-8")?
        .trim()
        .to_string();

    Ok(PathBuf::from(path_str))
}

/// Lists every git remote in the current repository, in `git remote -v` order.
///
/// Returns `(name, url)` pairs with duplicate `(name, url)` combinations
/// collapsed (`git remote -v` prints a fetch and a push line per remote).
pub(crate) async fn list_remotes() -> Result<Vec<(String, String)>> {
    let output = Command::new("git")
        .arg("remote")
        .arg("-v")
        .output()
        .await
        .context("Failed to execute git remote -v")?;

    if !output.status.success() {
        anyhow::bail!("Failed to list git remotes");
    }

    let remote_lines =
        String::from_utf8(output.stdout).context("Git remote -v output is not valid UTF-8")?;

    Ok(parse_remote_lines(&remote_lines))
}

/// Parses `git remote -v` output into deduplicated `(name, url)` pairs.
fn parse_remote_lines(output: &str) -> Vec<(String, String)> {
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !remotes.iter().any(|(n, u)| n == name && u == url) {
            remotes.push((name.to_string(), url.to_string()));
        }
    }
    remotes
}

/// Orders recognized GitHub remote URLs with `origin` first.
///
/// Remotes whose host isn't in `host_registry` are dropped.
pub(crate) fn github_remote_urls(
    remotes: &[(String, String)],
    host_registry: &HostRegistry,
) -> Vec<String> {
    // Compute once, reuse across every remote line.
    let url_hosts = host_registry.all_url_hosts();
    let mut origin: Vec<String> = Vec::new();
    let mut others: Vec<String> = Vec::new();
    for (name, url) in remotes {
        if !url_matches_any_host(url, &url_hosts) {
            continue;
        }
        if name == "origin" {
            origin.push(url.clone());
        } else {
            others.push(url.clone());
        }
    }
    origin.extend(others);
    origin
}

/// `origin` remote URL of the git checkout at `path`.
///
/// Clears inherited `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`/
/// `GIT_COMMON_DIR` so the caller's environment can't make git answer for
/// another repository instead of `path` (`GIT_COMMON_DIR` alone would
/// redirect where git reads `config`, and with it the remotes).
pub(crate) async fn origin_url_in(path: &std::path::Path) -> Result<String> {
    let output = tokio::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .await
        .context("Failed to run git remote get-url origin")?;
    if !output.status.success() {
        anyhow::bail!(
            "git remote get-url origin failed in {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Gets the GitHub remote URL from the current git repository
/// Tries "origin" first, then falls back to the first GitHub remote found
pub(crate) async fn get_github_remote(host_registry: &HostRegistry) -> Result<String> {
    let remotes = list_remotes().await?;
    github_remote_urls(&remotes, host_registry)
        .into_iter()
        .next()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No GitHub remote found. Add a GitHub remote or provide the full issue URL.\n\
                 Example: git remote add origin https://github.com/owner/repo.git"
            )
        })
}

/// Supported URL schemes for GitHub remotes and web URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitUrlScheme {
    Https,
    Http,
    Ssh,
}

/// A GitHub-style URL split into scheme, hostname, and remainder.
///
/// The hostname has any `:port` suffix stripped so callers can compare it
/// directly to configured host names.
#[derive(Debug, Clone)]
pub(crate) struct GitUrlParts<'a> {
    pub(crate) scheme: GitUrlScheme,
    /// Hostname with any port stripped.
    pub(crate) host: &'a str,
    /// The explicit `:port` from the authority, without the colon, when the
    /// URL carried one. Deliberately kept out of [`GitUrlParts::host`] so a
    /// port never participates in host-identity comparisons.
    pub(crate) port: Option<&'a str>,
    /// Everything after the authority. For HTTPS/HTTP URLs this includes the
    /// leading `/` (e.g. `/owner/repo.git`); for SSH (`git@host:path`) it's
    /// the path with no leading slash.
    pub(crate) rest: &'a str,
}

/// Splits a URL into scheme, hostname (port stripped), and remainder.
///
/// Accepts `https://<host>[:port]/<rest>`, `http://<host>[:port]/<rest>`, and
/// SSH (`git@<host>:<rest>`). Returns `None` for URLs with an unsupported
/// scheme, HTTP userinfo (`https://user@host/...`), or an empty hostname.
pub(crate) fn split_github_url(url: &str) -> Option<GitUrlParts<'_>> {
    if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        if host.is_empty() {
            return None;
        }
        // `git@host:owner/repo` has no port slot — the colon introduces the path.
        return Some(GitUrlParts {
            scheme: GitUrlScheme::Ssh,
            host,
            port: None,
            rest: path,
        });
    }
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        (GitUrlScheme::Https, r)
    } else {
        let r = url.strip_prefix("http://")?;
        (GitUrlScheme::Http, r)
    };
    // The authority runs up to the first path/query/fragment separator.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let path = &rest[auth_end..];
    // Reject HTTP userinfo (`user[:pass]@host`) — not in scope.
    if authority.contains('@') {
        return None;
    }
    // Split an optional `:port` off the authority. The port is carried
    // separately so host comparisons stay portless.
    //
    // A bracketed IPv6 literal (`[2001:db8::1]:8443`) is out of scope: the
    // first colon lands inside the brackets, the digit check below fails, and
    // the URL is rejected. GitHub remotes are hostnames in practice, and
    // rejecting is safer than truncating a host at the wrong colon.
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => {
            // Reject a malformed port rather than treating `host:` or
            // `host:abc` as a valid authority.
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (h, Some(p))
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    Some(GitUrlParts {
        scheme,
        host,
        port,
        rest: path,
    })
}

/// Checks whether `url`'s hostname matches any entry in `hosts`, across the
/// supported URL shapes (HTTPS, HTTP, SSH) and with any `:port` stripped.
///
/// Takes a pre-computed slice so callers that check many URLs in a row can
/// build the host list once via [`HostRegistry::all_url_hosts`]. Recognises
/// every API host and every configured `web_url` host in the registry.
fn url_matches_any_host(url: &str, hosts: &[String]) -> bool {
    let Some(parts) = split_github_url(url) else {
        return false;
    };
    hosts.iter().any(|h| h.eq_ignore_ascii_case(parts.host))
}

/// Parses a GitHub remote URL to extract host, owner, and repo name.
///
/// Accepts HTTPS, HTTP, and SSH formats for any configured GitHub host,
/// including URLs with an explicit port (e.g.
/// `https://ghe.example.com:8443/owner/repo.git`):
/// - `https://<host>[:port]/owner/repo.git`
/// - `http://<host>[:port]/owner/repo.git`
/// - `git@<host>:owner/repo.git`
///
/// Matches against every API host and every configured `web_url` host in
/// `host_registry`. The returned host is always the canonical API host, even
/// when the input used a web UI hostname.
pub(crate) fn parse_github_remote(
    url: &str,
    host_registry: &HostRegistry,
) -> Result<(String, String, String)> {
    let parts =
        split_github_url(url).ok_or_else(|| anyhow::anyhow!("Not a GitHub URL: {}", url))?;

    let url_hosts = host_registry.all_url_hosts();
    if !url_hosts.iter().any(|h| h.eq_ignore_ascii_case(parts.host)) {
        anyhow::bail!("Not a GitHub URL: {}", url);
    }

    let path = parts
        .rest
        .trim_start_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 || segs[0].is_empty() || segs[1].is_empty() {
        anyhow::bail!("Could not parse GitHub URL: {}", url);
    }
    // The host matched a known API or web_url host, so canonicalization cannot fail.
    let canonical = host_registry
        .canonical_host(parts.host)
        .expect("matched host is always resolvable");
    Ok((canonical, segs[0].to_string(), segs[1].to_string()))
}

/// Resolves the `GH_HOST` value for a remote URL.
///
/// Like [`parse_github_remote`] this canonicalizes a web UI hostname to its
/// API host, but the returned string additionally carries the remote's
/// explicit `:port` when the remote already pointed at the API host. `gh`
/// needs the port to reach a GHES instance served off 443; host *identity*
/// (config lookups, registry matching) never does, which is why the port is
/// reattached only here and never in [`parse_github_remote`].
///
/// When the remote used a configured `web_url` host, its port belongs to the
/// web UI and is dropped — the API host's port, if any, is the config's to
/// state.
///
/// A port that merely spells out the scheme's default (`:443` for HTTPS,
/// `:80` for HTTP) is dropped too: `gh` keys `hosts.yml` by the literal
/// `GH_HOST`, so `github.com:443` would miss the existing `github.com` login.
///
/// A git remote is authoritative for its own authority: even when a
/// configured `web_url` shares it (`web_url = "https://ghe.example.com:8443"`
/// with the repo cloned from that same address), the port is kept. Issue/PR
/// web links are not authoritative in that way; callers recording one check
/// [`is_web_url_authority`] first.
pub(crate) fn remote_gh_host(url: &str, host_registry: &HostRegistry) -> Option<String> {
    let parts = split_github_url(url)?;
    let canonical = host_registry.canonical_host(parts.host)?;
    match parts.port {
        Some(port)
            if canonical.eq_ignore_ascii_case(parts.host)
                && !is_scheme_default_port(parts.scheme, port) =>
        {
            Some(format!("{}:{}", canonical, port))
        }
        _ => Some(canonical),
    }
}

/// Whether `parts` points at a configured `web_url`'s authority: same
/// hostname and same effective port (an omitted port counts as the scheme
/// default).
///
/// A `web_url` may share its hostname with the API host and differ only by
/// port (`web_url = "https://ghe.example.com:443"` with the API on `:8443`).
/// Comparing hostnames alone can't tell those apart, so callers that treat a
/// port as the API's must check the full authority first.
pub(crate) fn is_web_url_authority(parts: &GitUrlParts<'_>, host_registry: &HostRegistry) -> bool {
    let effective = |p: &GitUrlParts<'_>| -> Option<String> {
        match (p.port, p.scheme) {
            (Some(port), _) => Some(port.trim_start_matches('0').to_string()),
            (None, GitUrlScheme::Https) => Some("443".to_string()),
            (None, GitUrlScheme::Http) => Some("80".to_string()),
            (None, GitUrlScheme::Ssh) => None,
        }
    };
    let Some(url_port) = effective(parts) else {
        return false;
    };
    host_registry.web_urls().any(|web_url| {
        split_github_url(web_url.trim()).is_some_and(|web| {
            web.host.eq_ignore_ascii_case(parts.host) && effective(&web).as_ref() == Some(&url_port)
        })
    })
}

/// Whether `port` is the default for `scheme` (`443` for HTTPS, `80` for
/// HTTP; leading zeros allowed). SSH-style `git@host:path` has no port slot.
pub(crate) fn is_scheme_default_port(scheme: GitUrlScheme, port: &str) -> bool {
    let port = port.trim_start_matches('0');
    match scheme {
        GitUrlScheme::Https => port == "443",
        GitUrlScheme::Http => port == "80",
        GitUrlScheme::Ssh => false,
    }
}

/// Represents a single entry from `git worktree list --porcelain` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeEntry {
    /// Filesystem path to the worktree
    pub(crate) path: PathBuf,
    /// Branch name (without refs/heads/ prefix), None for detached HEAD or bare entries
    pub(crate) branch: Option<String>,
    /// Whether this is the bare repository itself
    pub(crate) bare: bool,
}

/// Parses `git worktree list --porcelain` output into structured entries.
///
/// This is the single source of truth for porcelain parsing, used by both
/// `GitRepo::find_worktree_for_branch` and the worktree scanner module.
///
/// Assumes well-formed porcelain output where each stanza is terminated by a
/// blank line. If a `worktree` line appears without a preceding blank line,
/// the in-progress entry is silently discarded (consistent with git's guarantee
/// for `--porcelain` output).
pub(crate) fn parse_porcelain_worktrees(output: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;
    let mut bare = false;

    for raw_line in output.lines() {
        // Normalize CRLF: str::lines() splits on \n but doesn't strip \r
        let line = raw_line.trim_end();
        if line.starts_with("worktree ") {
            current_branch = None; // reset stale branch from prior incomplete stanza
            bare = false;
            current_path = Some(PathBuf::from(line.strip_prefix("worktree ").unwrap()));
        } else if line.starts_with("branch ") {
            let branch_ref = line.strip_prefix("branch ").unwrap();
            current_branch = branch_ref
                .strip_prefix("refs/heads/")
                .map(|s| s.to_string());
        } else if line == "bare" {
            bare = true;
        } else if line.is_empty() {
            if let Some(path) = current_path.take() {
                entries.push(WorktreeEntry {
                    path,
                    branch: current_branch.take(),
                    bare,
                });
            }
            current_branch = None;
        }
    }

    // Handle last entry if output doesn't end with a blank line
    if let Some(path) = current_path {
        entries.push(WorktreeEntry {
            path,
            branch: current_branch,
            bare,
        });
    }

    entries
}

/// Validates a branch name according to Git ref naming rules
fn validate_branch_name(branch_name: &str) -> Result<()> {
    if branch_name.is_empty() {
        anyhow::bail!("Branch name cannot be empty");
    }

    if branch_name.starts_with('-') {
        anyhow::bail!("Branch name cannot start with '-'");
    }

    // Git ref name validation
    if branch_name.contains("..")
        || branch_name.contains("@{")
        || branch_name.contains('\\')
        || branch_name.ends_with('.')
        || branch_name.ends_with(".lock")
        || branch_name.contains('\x00')
    {
        anyhow::bail!("Invalid branch name: {}", branch_name);
    }

    Ok(())
}

/// Configures git hooks in a worktree if a `.githooks/` directory exists.
///
/// Projects that use the `.githooks/` convention get `core.hooksPath` set
/// automatically so that pre-commit hooks (formatting, linting, tests) run
/// inside minion worktrees — preventing trivial CI failures.
async fn configure_hooks(worktree_path: &Path) -> Result<()> {
    let githooks_dir = worktree_path.join(".githooks");
    if !githooks_dir.is_dir() {
        return Ok(());
    }

    // Check if core.hooksPath is already set — don't overwrite existing config
    let existing = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .arg("config")
        .arg("core.hooksPath")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .ok();

    if let Some(ref out) = existing {
        if out.status.success() {
            let current = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !current.is_empty() && current != ".githooks" {
                log::debug!(
                    "core.hooksPath already set to '{}' in {}, skipping",
                    current,
                    worktree_path.display()
                );
                return Ok(());
            }
            if current == ".githooks" {
                return Ok(());
            }
        }
    }

    let output = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .arg("config")
        .arg("core.hooksPath")
        .arg(".githooks")
        // Clear git env vars that may be inherited from a parent git process
        // (e.g., pre-commit hook), which would cause git to operate on the
        // parent repo instead of the target worktree.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .context("Failed to execute git config core.hooksPath")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to configure git hooks: {}", stderr);
    }

    log::info!(
        "Configured core.hooksPath=.githooks in {}",
        worktree_path.display()
    );
    Ok(())
}

/// Represents a Git repository with owner and repo name
pub(crate) struct GitRepo {
    owner: String,
    repo: String,
    /// GitHub hostname (e.g., "github.com" or "ghe.example.com")
    host: String,
    bare_path: PathBuf,
}

impl GitRepo {
    /// Create a new GitRepo instance
    pub(crate) fn new(
        owner: impl Into<String>,
        repo: impl Into<String>,
        host: impl Into<String>,
        bare_path: PathBuf,
    ) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
            host: host.into(),
            bare_path,
        }
    }

    /// Ensures the repository is cloned as a bare repository
    /// If the repository doesn't exist, it will be cloned
    /// If it already exists, it will fetch the latest changes
    ///
    /// Authentication is handled in the following order:
    /// 1. If `GRU_GITHUB_TOKEN` is set, use it via credential helper
    /// 2. Otherwise, use system git credentials (SSH keys, credential helpers, etc.)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The git clone or fetch command fails (network issues, authentication, etc.)
    /// - Unable to create parent directories
    pub(crate) async fn ensure_bare_clone(&self) -> Result<()> {
        let token = std::env::var("GRU_GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());

        // Check if the bare repository already exists
        if self.bare_path.exists() {
            // Ensure the fetch refspec maps remote branches into refs/remotes/origin/*
            // (the standard git tracking convention). This is set unconditionally so
            // that repos cloned before this convention was adopted are also corrected.
            // With this refmap, plain `git fetch origin` (e.g. run by agents) never
            // tries to update a ref checked out in a worktree. Failure is non-fatal —
            // the repo remains usable, but agents running plain `git fetch origin`
            // may still hit the worktree-checkout conflict on that repo.
            match Command::new("git")
                .arg("-C")
                .arg(&self.bare_path)
                .arg("config")
                .arg("remote.origin.fetch")
                .arg("+refs/heads/*:refs/remotes/origin/*")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .await
            {
                Err(e) => log::warn!(
                    "{}/{}: could not update fetch refspec: {}",
                    self.owner,
                    self.repo,
                    e
                ),
                Ok(out) if !out.status.success() => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    log::warn!(
                        "{}/{}: git config for fetch refspec exited {:?}: {}",
                        self.owner,
                        self.repo,
                        out.status.code(),
                        stderr.trim()
                    );
                }
                Ok(_) => {}
            }

            // Fetch only the default branch to keep it up to date for new worktree creation.
            // Feature branches are fetched on demand via fetch_branch().
            let mut fetched = false;
            for branch in DEFAULT_BRANCHES {
                // Skip origin/-prefixed entries; we fetch from origin by branch name
                if branch.starts_with("origin/") {
                    continue;
                }

                let auth = git_command_with_auth(token.as_deref())?;
                let AuthenticatedGitCommand {
                    mut cmd,
                    _askpass_file,
                } = auth;
                let output = cmd
                    .arg("-C")
                    .arg(&self.bare_path)
                    .arg("fetch")
                    .arg("origin")
                    .arg(format!("+refs/heads/{}:refs/heads/{}", branch, branch))
                    .output()
                    .await
                    .context("Failed to execute git fetch")?;

                if output.status.success() {
                    fetched = true;
                    break;
                }

                let stderr = String::from_utf8_lossy(&output.stderr);

                // If the default branch is checked out in a worktree, git refuses
                // to update it. Treat this like a missing branch and try the next.
                if stderr.contains("refusing to fetch into branch")
                    && stderr.contains("checked out at")
                {
                    log::debug!(
                        "Branch '{}' is checked out in a worktree, skipping fetch",
                        branch
                    );
                    continue;
                }

                // Only continue to the next candidate if this branch doesn't exist on remote.
                // Different git versions may produce different messages, so check several.
                // For any other failure (auth, network, etc.), propagate the error immediately.
                let is_missing_ref = stderr.contains("couldn't find remote ref")
                    || stderr.contains("could not find remote ref")
                    || stderr.contains("no such ref")
                    || stderr.contains("unknown revision");

                if !is_missing_ref {
                    anyhow::bail!(
                        "git fetch failed for branch '{}' with exit code {:?}: {}",
                        branch,
                        output.status.code(),
                        redact_credentials(stderr.trim())
                    );
                }
            }

            if !fetched {
                log::warn!(
                    "Could not fetch any default branch ({}). \
                     The local copy may be stale, but feature branches will be fetched on demand.",
                    DEFAULT_BRANCHES
                        .iter()
                        .filter(|b| !b.starts_with("origin/"))
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }

            // Refresh origin/HEAD after fetch so default branch changes on the
            // remote (e.g., master → main) are reflected locally.
            self.update_origin_head(token.as_deref()).await;
        } else {
            // Clone as bare repository
            // `self.host` is a portless identity; clone from the reachable
            // endpoint so a GHES instance off 443 is actually reachable.
            let url = repo_url(&self.host, &self.owner, &self.repo);

            // Create parent directory if it doesn't exist
            if let Some(parent) = self.bare_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .context("Failed to create parent directory for bare repository")?;
            }

            let auth = git_command_with_auth(token.as_deref())?;
            let AuthenticatedGitCommand {
                mut cmd,
                _askpass_file,
            } = auth;

            cmd.arg("clone")
                .arg("--bare")
                .arg(&url)
                .arg(&self.bare_path);

            let output = cmd.output().await.context("Failed to execute git clone")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "git clone failed with exit code {:?}: {}",
                    output.status.code(),
                    redact_credentials(&stderr)
                );
            }

            // Configure fetch refspec to map remote branches into refs/remotes/origin/*
            // (the standard git convention). Using refs/remotes/origin/* instead of
            // refs/heads/* means `git fetch origin` (with no explicit refspec) never tries
            // to update a ref that may be checked out in a worktree, eliminating the
            // "refusing to fetch into branch" error that occurs when another worktree has
            // the default branch checked out.
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.bare_path)
                .arg("config")
                .arg("remote.origin.fetch")
                .arg("+refs/heads/*:refs/remotes/origin/*")
                .output()
                .await
                .context("Failed to execute git config for remote.origin.fetch")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "git config remote.origin.fetch failed with exit code {:?}: {}",
                    output.status.code(),
                    stderr
                );
            }

            // Set origin/HEAD so default branch detection works in worktrees
            // via `git symbolic-ref refs/remotes/origin/HEAD`
            self.update_origin_head(token.as_deref()).await;
        }

        Ok(())
    }

    /// Updates `refs/remotes/origin/HEAD` so that worktrees can detect the
    /// default branch via `git symbolic-ref refs/remotes/origin/HEAD` without
    /// needing an API call.
    ///
    /// Uses `git ls-remote --symref origin HEAD` to discover the remote's
    /// default branch, then writes the symbolic-ref directly. This avoids
    /// `git remote set-head --auto`, which fails on bare repos where
    /// `refs/remotes/origin/<branch>` has not yet been populated (bare clones
    /// place branches under `refs/heads/*`, and explicit-refspec fetches never
    /// touch `refs/remotes/origin/*`).
    ///
    /// Failures are logged but not propagated — this is a best-effort
    /// optimisation that doesn't block clone or fetch.
    async fn update_origin_head(&self, token: Option<&str>) {
        let result: Result<()> = async {
            let auth = git_command_with_auth(token)?;
            let AuthenticatedGitCommand {
                mut cmd,
                _askpass_file,
            } = auth;
            let output = cmd
                .arg("-C")
                .arg(&self.bare_path)
                .args(["ls-remote", "--symref", "origin", "HEAD"])
                .output()
                .await
                .context("Failed to execute git ls-remote")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "git ls-remote exited {:?}: {}",
                    output.status.code(),
                    redact_credentials(stderr.trim())
                );
            }

            let stdout = String::from_utf8_lossy(&output.stdout);
            let default_ref = parse_symref_head(&stdout).ok_or_else(|| {
                anyhow::anyhow!("could not parse default branch from ls-remote --symref output")
            })?;

            // parse_symref_head guarantees the refs/heads/ prefix.
            let branch = default_ref
                .strip_prefix("refs/heads/")
                .expect("parse_symref_head returned non-refs/heads/ ref");
            let target = format!("refs/remotes/origin/{}", branch);

            // symbolic-ref is a local-only operation; no auth needed.
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.bare_path)
                .args(["symbolic-ref", "refs/remotes/origin/HEAD", &target])
                .output()
                .await
                .context("Failed to execute git symbolic-ref")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "git symbolic-ref exited {:?}: {}",
                    output.status.code(),
                    stderr.trim()
                );
            }
            Ok(())
        }
        .await;

        if let Err(e) = result {
            log::warn!(
                "{}/{}: could not update origin/HEAD: {}",
                self.owner,
                self.repo,
                e
            );
        }
    }

    /// Determines the default branch to use as base for new worktrees
    ///
    /// Queries the remote repository to discover the actual default branch dynamically.
    /// This works with any default branch name (main, master, develop, trunk, etc.).
    ///
    /// Falls back to [`DEFAULT_BRANCHES`] if remote query fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The bare repository doesn't exist
    /// - Remote query fails and fallback branches don't exist
    async fn get_base_branch(&self) -> Result<String> {
        if !self.bare_path.exists() {
            anyhow::bail!(
                "Bare repository does not exist at {}",
                self.bare_path.display()
            );
        }

        // Query the remote to discover the default branch
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.bare_path)
            .arg("ls-remote")
            .arg("--symref")
            .arg("origin")
            .arg("HEAD")
            .output()
            .await
            .context("Failed to query remote for default branch")?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(full_ref) = parse_symref_head(&stdout) {
                let branch_name = full_ref
                    .strip_prefix("refs/heads/")
                    .expect("parse_symref_head returned non-refs/heads/ ref");
                // Bare repos may store branches either directly ("main") or with
                // remote prefix ("origin/main") depending on how they were cloned.
                // Try both patterns and return whichever exists.
                for candidate in [branch_name.to_string(), format!("origin/{}", branch_name)] {
                    let check = Command::new("git")
                        .arg("-C")
                        .arg(&self.bare_path)
                        .arg("rev-parse")
                        .arg("--verify")
                        .arg(&candidate)
                        .output()
                        .await;

                    if let Ok(result) = check {
                        if result.status.success() {
                            return Ok(candidate);
                        }
                    }
                }
            }
        }

        // Fallback to trying common default branch names
        for branch in DEFAULT_BRANCHES {
            let check = Command::new("git")
                .arg("-C")
                .arg(&self.bare_path)
                .arg("rev-parse")
                .arg("--verify")
                .arg(branch)
                .output()
                .await
                .with_context(|| format!("Failed to check if branch '{}' exists", branch))?;

            if check.status.success() {
                return Ok(branch.to_string());
            }
        }

        anyhow::bail!(
            "Could not determine default branch from remote and fallback branches not found. \
             Tried: {}. Ensure the repository has been fetched with ensure_bare_clone().",
            DEFAULT_BRANCHES.join(", ")
        )
    }

    /// Fetches the default branch from origin immediately before creating a new worktree.
    ///
    /// In a bare repository, `git fetch +refs/heads/main:refs/heads/main` fails because
    /// git considers the bare repo HEAD to be "checked out" on that branch and refuses
    /// to update it. Using `--update-head-ok` bypasses this restriction, ensuring the
    /// local `main` ref is always up-to-date before we branch off it.
    ///
    /// Any failure (network blip, missing git binary, disk full for askpass temp file)
    /// logs a warning and returns `Ok(())` — a slightly stale base is acceptable, but
    /// Minion startup must not be blocked.
    async fn fetch_default_branch_for_worktree(&self) -> Result<()> {
        let token = std::env::var("GRU_GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());

        for branch in DEFAULT_BRANCHES {
            if branch.starts_with("origin/") {
                continue;
            }

            // `git_command_with_auth` creates a NamedTempFile for the askpass script.
            // It must be constructed inside the loop so the file outlives the command.
            let auth = match git_command_with_auth(token.as_deref()) {
                Ok(a) => a,
                Err(e) => {
                    log::warn!(
                        "Failed to build auth for fetch before worktree creation: {} \
                         — proceeding with possibly stale base",
                        e
                    );
                    return Ok(());
                }
            };
            let AuthenticatedGitCommand {
                mut cmd,
                _askpass_file,
            } = auth;
            let output = match cmd
                .arg("-C")
                .arg(&self.bare_path)
                .arg("fetch")
                .arg("--update-head-ok")
                .arg("origin")
                .arg(format!("+refs/heads/{}:refs/heads/{}", branch, branch))
                .output()
                .await
            {
                Ok(o) => o,
                Err(e) => {
                    log::warn!(
                        "Failed to spawn git fetch before worktree creation: {} \
                         — proceeding with possibly stale base",
                        e
                    );
                    return Ok(());
                }
            };

            if output.status.success() {
                log::debug!(
                    "Fetched default branch '{}' before worktree creation",
                    branch
                );
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr);

            // If this branch doesn't exist on the remote, try the next candidate.
            let is_missing_ref = stderr.contains("couldn't find remote ref")
                || stderr.contains("could not find remote ref")
                || stderr.contains("no such ref")
                || stderr.contains("unknown revision");

            if is_missing_ref {
                continue;
            }

            // For other errors (auth, network, etc.), warn and return — don't block startup.
            log::warn!(
                "Failed to fetch '{}' before worktree creation (exit code {:?}): {} \
                 — proceeding with possibly stale base",
                branch,
                output.status.code(),
                redact_credentials(stderr.trim())
            );
            return Ok(());
        }

        log::warn!(
            "Could not find a default branch to fetch before worktree creation \
             — proceeding with possibly stale base"
        );
        Ok(())
    }

    /// Creates a new worktree from the bare repository
    /// The worktree will have a new branch checked out
    ///
    /// If the branch already exists (from a previous minion), it will check it out.
    /// If the branch doesn't exist, it will be created based on the repository's default
    /// branch (as determined by querying the remote, e.g., origin/main, origin/master, origin/develop, origin/trunk, etc.).
    /// If git reports that the worktree is already checked out elsewhere, this will fail
    /// with an error (respecting git's internal locking).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The bare repository doesn't exist
    /// - The branch name is invalid
    /// - The branch is already checked out in another worktree
    /// - Git worktree creation fails
    pub(crate) async fn create_worktree(
        &self,
        branch_name: &str,
        worktree_path: &Path,
    ) -> Result<()> {
        // Validate branch name
        validate_branch_name(branch_name)?;

        // Ensure the bare repository exists first
        if !self.bare_path.exists() {
            anyhow::bail!(
                "Bare repository does not exist at {}. Call ensure_bare_clone() first.",
                self.bare_path.display()
            );
        }

        // Check if the branch already exists
        let branch_check = Command::new("git")
            .arg("-C")
            .arg(&self.bare_path)
            .arg("show-ref")
            .arg("--verify")
            .arg(format!("refs/heads/{}", branch_name))
            .output()
            .await
            .context("Failed to check if branch exists")?;

        let branch_exists = branch_check.status.success();

        // Create or checkout the worktree
        // Let git handle directory creation and locking
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&self.bare_path)
            .arg("worktree")
            .arg("add")
            .arg(worktree_path);

        if branch_exists {
            // Branch exists, just check it out
            cmd.arg(branch_name);
        } else {
            // Branch doesn't exist, create it based on the default branch.
            // Fetch the default branch first so the new worktree branches off the
            // latest commit and not a stale snapshot from when the bare repo was cloned.
            if let Err(e) = self.fetch_default_branch_for_worktree().await {
                log::warn!(
                    "Failed to fetch default branch before creating worktree '{}': {} \
                     — proceeding with possibly stale base",
                    branch_name,
                    e
                );
            }
            let base_branch = self.get_base_branch().await?;
            cmd.arg("-b").arg(branch_name).arg(base_branch);
        }

        let output = cmd
            .output()
            .await
            .context("Failed to execute git worktree add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Provide helpful error messages for common cases
            if stderr.contains("already checked out") {
                anyhow::bail!(
                    "Branch '{}' is already checked out in another worktree. \
                     Another minion may be working on this issue. \
                     Check active worktrees with: git -C {} worktree list",
                    branch_name,
                    self.bare_path.display()
                );
            }

            anyhow::bail!(
                "git worktree add failed with exit code {:?}: {}",
                output.status.code(),
                stderr
            );
        }

        if let Err(e) = configure_hooks(worktree_path).await {
            log::warn!(
                "Failed to configure git hooks in {}: {}",
                worktree_path.display(),
                e
            );
        }

        Ok(())
    }

    /// Creates a worktree for an existing branch
    /// Unlike create_worktree, this checks out an existing branch instead of creating a new one
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The bare repository doesn't exist
    /// - The branch name is invalid or doesn't exist
    /// - The worktree path already exists
    /// - Git worktree creation fails
    pub(crate) async fn checkout_worktree(
        &self,
        branch_name: &str,
        worktree_path: &Path,
    ) -> Result<()> {
        // Validate branch name
        validate_branch_name(branch_name)?;

        // Ensure the bare repository exists first
        if !self.bare_path.exists() {
            anyhow::bail!(
                "Bare repository does not exist at {}. Call ensure_bare_clone() first.",
                self.bare_path.display()
            );
        }

        // Check if worktree path already exists (defensive check)
        // Callers should check for existence first to provide better error messages
        if worktree_path.exists() {
            anyhow::bail!(
                "Worktree path already exists: {}. This is likely a programming error - \
                 the caller should check for existing worktrees before calling this method.",
                worktree_path.display()
            );
        }

        // Create parent directory if it doesn't exist
        if let Some(parent) = worktree_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .context("Failed to create parent directory for worktree")?;
        }

        // Create the worktree for an existing branch (no -b flag)
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.bare_path)
            .arg("worktree")
            .arg("add")
            .arg(worktree_path)
            .arg(branch_name)
            .output()
            .await
            .context("Failed to execute git worktree add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "git worktree add failed with exit code {:?}: {}",
                output.status.code(),
                stderr
            );
        }

        if let Err(e) = configure_hooks(worktree_path).await {
            log::warn!(
                "Failed to configure git hooks in {}: {}",
                worktree_path.display(),
                e
            );
        }

        Ok(())
    }

    /// Finds an existing worktree that has the specified branch checked out
    ///
    /// Uses `git worktree list --porcelain` to get machine-readable output
    /// and parses it to find if the branch is currently checked out in any worktree.
    ///
    /// Note: This only matches worktrees with branches checked out, not:
    /// - Detached HEAD worktrees
    /// - The bare repository itself
    ///
    /// # Arguments
    ///
    /// * `branch_name` - The branch name without the `refs/heads/` prefix
    ///   (e.g., "main" or "minion/issue-64-M0u1")
    ///
    /// # Returns
    ///
    /// - `Ok(Some(PathBuf))` if a worktree with the branch is found
    /// - `Ok(None)` if no worktree has the branch checked out
    /// - `Err` if the git command fails or the bare repository doesn't exist
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The branch name is invalid
    /// - The bare repository doesn't exist
    /// - The git worktree list command fails
    pub(crate) async fn find_worktree_for_branch(
        &self,
        branch_name: &str,
    ) -> Result<Option<PathBuf>> {
        // Validate branch name
        validate_branch_name(branch_name)?;

        if !self.bare_path.exists() {
            anyhow::bail!(
                "Bare repository does not exist at {}",
                self.bare_path.display()
            );
        }

        let output = Command::new("git")
            .arg("-C")
            .arg(&self.bare_path)
            .arg("worktree")
            .arg("list")
            .arg("--porcelain")
            .output()
            .await
            .context("Failed to execute git worktree list")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "git worktree list failed with exit code {:?}: {}",
                output.status.code(),
                stderr
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let entries = parse_porcelain_worktrees(&stdout);

        Ok(entries.into_iter().find_map(|entry| {
            if entry.branch.as_deref() == Some(branch_name) {
                Some(entry.path)
            } else {
                None
            }
        }))
    }

    /// Fetches the latest changes for a branch in the bare repository
    /// This is useful for updating an existing worktree's branch before checking it out
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The bare repository doesn't exist
    /// - The branch name is invalid
    /// - The git fetch command fails
    pub(crate) async fn fetch_branch(&self, branch_name: &str) -> Result<()> {
        // Validate branch name using existing validation
        validate_branch_name(branch_name)?;

        if !self.bare_path.exists() {
            anyhow::bail!(
                "Bare repository does not exist at {}",
                self.bare_path.display()
            );
        }

        // Fetch the specific branch with explicit refspec
        // +refs/heads/branch:refs/heads/branch ensures we:
        // 1. Fetch from the remote's refs/heads/branch
        // 2. Update the local refs/heads/branch (even if non-fast-forward due to +)
        let token = std::env::var("GRU_GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());

        let auth = git_command_with_auth(token.as_deref())?;
        let AuthenticatedGitCommand {
            mut cmd,
            _askpass_file,
        } = auth;
        let output = cmd
            .arg("-C")
            .arg(&self.bare_path)
            .arg("fetch")
            .arg("origin")
            .arg(format!(
                "+refs/heads/{}:refs/heads/{}",
                branch_name, branch_name
            ))
            .output()
            .await
            .context("Failed to execute git fetch")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "Failed to fetch branch '{}' from origin in repository {}: git fetch exited with code {:?}: {}",
                branch_name,
                self.bare_path.display(),
                output.status.code(),
                redact_credentials(stderr.trim())
            );
        }

        Ok(())
    }
}

/// Outcome of [`sync_with_remote_branch`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemoteSync {
    /// The remote branch does not exist (nothing to integrate).
    NoRemoteBranch,
    /// HEAD already contains every commit on the remote branch.
    UpToDate,
    /// The remote branch had commits HEAD lacked; local commits were rebased
    /// on top of it.
    Integrated,
    /// Someone rewrote the remote branch (force-push) and HEAD had no
    /// local-only commits, so HEAD was moved to the new remote tip.
    ResetToRemote,
}

/// Runs git in `worktree_path` with repo-selection env vars cleared, so the
/// command targets the worktree even when invoked from inside a git hook.
/// `LC_ALL=C` keeps stderr in English for the few messages we match on.
async fn run_git_in(worktree_path: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("LC_ALL", "C")
        .output()
        .await
        .with_context(|| format!("Failed to execute git {}", args.join(" ")))
}

/// Like [`run_git_in`], for commands that talk to the remote (fetch, push):
/// authenticates with `GRU_GITHUB_TOKEN` via `GIT_ASKPASS` when it's set, the
/// same way `ensure_bare_clone` and `fetch_branch` do.
async fn run_git_remote_in(worktree_path: &Path, args: &[&str]) -> Result<std::process::Output> {
    let token = std::env::var("GRU_GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    // `_askpass_file` must outlive the command: dropping it deletes the script.
    let AuthenticatedGitCommand {
        mut cmd,
        _askpass_file,
    } = git_command_with_auth(token.as_deref())?;
    cmd.arg("-C")
        .arg(worktree_path)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("LC_ALL", "C")
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("Failed to execute git {}", args.join(" ")))
}

/// Resolves a ref to a commit SHA in the worktree, or `None` if it doesn't exist.
async fn resolve_ref(worktree_path: &Path, refname: &str) -> Result<Option<String>> {
    let spec = format!("{refname}^{{commit}}");
    let out = run_git_in(worktree_path, &["rev-parse", "--verify", "--quiet", &spec]).await?;
    if !out.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!sha.is_empty()).then_some(sha))
}

/// What [`operation_in_progress`] calls a series of commits of which some are
/// still to be picked or reverted.
const UNFINISHED_SERIES: &str = "cherry-pick or revert";

/// How to end operation `op` if it was given up, to be put after "is in
/// progress". Empty for those that show in `git status` as unfinished work.
///
/// `git reset --hard` leaves a series open although the checkout is clean then.
pub(crate) fn abandoned_operation_hint(op: &str) -> &'static str {
    if op == UNFINISHED_SERIES {
        " (if it was given up, `git cherry-pick --quit` or `git revert --quit` ends it and leaves \
         HEAD and all files as they are)"
    } else {
        ""
    }
}

/// Returns the git operation in progress in the worktree (rebase, merge,
/// cherry-pick, revert, bisect), if any.
pub(crate) async fn operation_in_progress(worktree_path: &Path) -> Result<Option<&'static str>> {
    let out = run_git_in(worktree_path, &["rev-parse", "--absolute-git-dir"]).await?;
    if !out.status.success() {
        anyhow::bail!(
            "git rev-parse --absolute-git-dir failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    operation_in_git_dir(Path::new(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Like [`operation_in_progress`], for the git directory of a worktree.
pub(crate) fn operation_in_git_dir(git_dir: &Path) -> Result<Option<&'static str>> {
    for (file, op) in [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        // Between two commits of a series, neither of the heads above exists.
        ("sequencer", UNFINISHED_SERIES),
        ("BISECT_LOG", "bisect"),
    ] {
        let path = git_dir.join(file);
        if path
            .try_exists()
            .with_context(|| format!("Failed to look for {}", path.display()))?
        {
            return Ok(Some(op));
        }
    }
    Ok(None)
}

/// Returns whether `ancestor` is an ancestor of (or equal to) `descendant`.
async fn is_ancestor(worktree_path: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let out = run_git_in(
        worktree_path,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .await?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git merge-base --is-ancestor {} {} failed: {}",
            ancestor,
            descendant,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Where to clone or fetch a repo from.
pub(crate) fn repo_url(host: &str, owner: &str, repo: &str) -> String {
    let endpoint = crate::github::gh_endpoint(host);
    format!("https://{endpoint}/{owner}/{repo}.git")
}

/// Gets the commits of a PR into the repo without updating any ref. In
/// particular not `origin/*`: every worktree shares those, and an agent's
/// `git push --force-with-lease` relies on them.
///
/// `remote` is a remote or URL of the repo that has the PR, which isn't `origin`
/// in a clone of a fork. After `timeout`, fails with a [`tokio::time::error::Elapsed`].
pub(crate) async fn fetch_pr_head(
    bare_repo: &Path,
    remote: &str,
    number: u64,
    timeout: std::time::Duration,
) -> Result<()> {
    let head = format!("refs/pull/{number}/head");
    let args = [
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--refmap=",
        remote,
        &head,
    ];
    let fetch = run_git_remote_in(bare_repo, &args);
    let output = tokio::time::timeout(timeout, fetch)
        .await
        .context("git fetch timed out")??;
    if !output.status.success() {
        anyhow::bail!(
            "git fetch failed: {}",
            redact_credentials(String::from_utf8_lossy(&output.stderr).trim())
        );
    }
    Ok(())
}

/// Fetches `origin/<branch>` into `refs/remotes/origin/<branch>` and returns
/// its SHA, or `None` if the branch doesn't exist on the remote.
async fn fetch_remote_branch(worktree_path: &Path, branch: &str) -> Result<Option<String>> {
    validate_branch_name(branch)?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut last_error = String::new();
    for (attempt, delay) in FETCH_RETRY_DELAYS.iter().enumerate() {
        if attempt > 0 {
            tokio::time::sleep(*delay).await;
        }
        let fetch =
            run_git_remote_in(worktree_path, &["fetch", "origin", "--refmap=", &refspec]).await?;
        if fetch.status.success() {
            return resolve_ref(worktree_path, &format!("refs/remotes/origin/{branch}")).await;
        }
        let stderr = String::from_utf8_lossy(&fetch.stderr);
        if stderr.contains("couldn't find remote ref") {
            return Ok(None);
        }
        last_error = redact_credentials(stderr.trim());
    }
    Err(RemoteFetchError {
        branch: branch.to_string(),
        detail: last_error,
    }
    .into())
}

/// Delay before each fetch attempt in [`fetch_remote_branch`] (first is
/// immediate), to ride out brief network or GitHub hiccups.
const FETCH_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(0),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(5),
];

/// `git fetch` of a PR branch kept failing (network, auth, GitHub outage).
///
/// Unlike an integration refusal (conflict, rewrite under local commits),
/// this says nothing about the branch, so callers can retry later instead of
/// escalating. Detect with [`is_remote_fetch_error`].
#[derive(Debug)]
pub(crate) struct RemoteFetchError {
    branch: String,
    detail: String,
}

impl std::fmt::Display for RemoteFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "git fetch of origin/{} failed: {}",
            self.branch, self.detail
        )
    }
}

impl std::error::Error for RemoteFetchError {}

/// Whether `err` (anywhere in its chain) is a [`RemoteFetchError`].
pub(crate) fn is_remote_fetch_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<RemoteFetchError>().is_some())
}

/// Per-worktree ref holding the remote tip this worktree last integrated.
///
/// Refs under `refs/worktree/` are private to each worktree, unlike
/// `refs/remotes/origin/*`, which every worktree of the shared bare repo (and
/// any plain `git fetch origin` in one of them) updates. Comparing against the
/// shared ref can't tell a force-push from a fast-forward once another
/// process has fetched; this ref only changes when this worktree syncs or
/// pushes.
///
/// Keyed by branch, so a record made while one branch was checked out is
/// never compared with another branch's remote tip.
pub(crate) fn synced_ref(branch: &str) -> String {
    format!("refs/worktree/gru-synced/{branch}")
}

/// Records `sha` as the tip of `origin/<branch>` this worktree has integrated.
async fn record_synced(worktree_path: &Path, branch: &str, sha: &str) -> Result<()> {
    let refname = synced_ref(branch);
    let out = run_git_in(worktree_path, &["update-ref", &refname, sha]).await?;
    if !out.status.success() {
        anyhow::bail!(
            "git update-ref {} failed: {}",
            refname,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Outcome of [`sync_and_push`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SyncedPush {
    /// HEAD was already on the remote.
    NothingToPush,
    /// HEAD was pushed.
    Pushed,
    /// `origin/<branch>` doesn't exist, so nothing was pushed. Every caller
    /// works on an existing PR; a missing branch means it was deleted (e.g.
    /// auto-deleted after merge), and pushing would recreate it.
    RemoteBranchMissing,
}

/// Integrates the remote branch into HEAD, then pushes HEAD if it's ahead.
///
/// This is the one way Gru pushes ordinary (non-rebase) work: CI fixes and
/// the commits an agent makes in review/comment rounds (agents are told not
/// to push themselves). Because Gru pushes, it can record exactly what it
/// pushed, so a later rewind of those commits by the author is recognised
/// as a rewrite by the next [`sync_with_remote_branch`].
///
/// The push leases against the tip just integrated, so a rewind or a new push
/// that lands between the sync and the push is rejected rather than
/// fast-forwarded over. Any sync or push failure is returned as an error and
/// nothing is pushed. A missing remote branch is never created
/// ([`SyncedPush::RemoteBranchMissing`]).
pub(crate) async fn sync_and_push(worktree_path: &Path, branch: &str) -> Result<SyncedPush> {
    // Pushing HEAD to `branch` is only right when `branch` is checked out. After
    // a failed rebase agent leaves the checkout detached or on another branch,
    // refuse rather than publish that work to the PR.
    let head_ref = run_git_in(worktree_path, &["symbolic-ref", "-q", "HEAD"]).await?;
    match head_ref.status.code() {
        Some(0) => {
            let current = String::from_utf8_lossy(&head_ref.stdout).trim().to_string();
            if current != format!("refs/heads/{branch}") {
                anyhow::bail!("refusing to push: checkout is on '{current}', not '{branch}'");
            }
        }
        // Exit 1 with `-q` means HEAD is detached.
        Some(1) => {
            anyhow::bail!("refusing to push: checkout is on a detached HEAD, not '{branch}'")
        }
        _ => anyhow::bail!(
            "could not read the checked-out branch: {}",
            String::from_utf8_lossy(&head_ref.stderr).trim()
        ),
    }
    if sync_with_remote_branch(worktree_path, branch).await? == RemoteSync::NoRemoteBranch {
        return Ok(SyncedPush::RemoteBranchMissing);
    }
    let remote = resolve_ref(worktree_path, &synced_ref(branch))
        .await?
        .context("sync did not record the integrated remote tip")?;
    let head = head_sha(worktree_path).await?;
    if remote == head {
        return Ok(SyncedPush::NothingToPush);
    }
    let lease = format!("--force-with-lease=refs/heads/{branch}:{remote}");
    let target = format!("HEAD:refs/heads/{branch}");
    let push = run_git_remote_in(worktree_path, &["push", &lease, "origin", &target]).await?;
    if !push.status.success() {
        anyhow::bail!(
            "git push to origin/{} failed: {}",
            branch,
            redact_credentials(String::from_utf8_lossy(&push.stderr).trim())
        );
    }
    record_synced(worktree_path, branch, &head).await?;
    Ok(SyncedPush::Pushed)
}

/// Returns the remote tip this worktree last integrated or pushed (the
/// per-worktree record kept by [`sync_with_remote_branch`] and the push
/// helpers), or `None` if there is no record yet.
///
/// Use this, not a fresh fetch, as the baseline for a rebase push: a fetch
/// after the sync could pick up an author's rewind that the rebase never
/// saw, and the push would then put the removed commits back.
pub(crate) async fn integrated_tip(worktree_path: &Path, branch: &str) -> Result<Option<String>> {
    validate_branch_name(branch)?;
    resolve_ref(worktree_path, &synced_ref(branch)).await
}

/// Whether HEAD has commits beyond the last tip this worktree integrated or
/// pushed for `branch`, without contacting the remote. Falls back to the
/// remote-tracking ref when there is no checkpoint yet, and to `true` (assume
/// pending) when neither exists.
pub(crate) async fn has_unpushed_commits(worktree_path: &Path, branch: &str) -> Result<bool> {
    validate_branch_name(branch)?;
    let base = match resolve_ref(worktree_path, &synced_ref(branch)).await? {
        Some(sha) => Some(sha),
        None => resolve_ref(worktree_path, &format!("refs/remotes/origin/{branch}")).await?,
    };
    match base {
        Some(b) => Ok(!is_ancestor(worktree_path, "HEAD", &b).await?),
        None => Ok(true),
    }
}

/// Runs `git -C path args` with the repository-selecting environment cleared
/// (so `-C` is authoritative even if Gru inherited `GIT_DIR` and friends) and a
/// timeout, so a hung checkout can't stall the caller.
pub(crate) async fn git_output(
    path: &Path,
    args: &[&str],
) -> std::io::Result<std::process::Output> {
    let run = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(std::time::Duration::from_secs(30), run)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "git timed out"))?
}

/// Uncommitted changes to tracked files (staged or not) in the checkout at
/// `path`, as `git status --porcelain` lines. Untracked files don't count.
pub(crate) async fn uncommitted_tracked_changes(path: &Path) -> Result<Vec<String>> {
    let out = git_output(path, &["status", "--porcelain", "--untracked-files=no"])
        .await
        .context("Failed to run git status")?;
    if !out.status.success() {
        anyhow::bail!(
            "git status failed in {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Whether `git status --porcelain` output lists changes that matter: tracked
/// edits or untracked files. With `legacy_layout` (the Minion directory is the
/// checkout), Gru's own untracked metadata files at the root don't count.
pub(crate) fn status_has_pending_changes(porcelain: &[u8], legacy_layout: bool) -> bool {
    String::from_utf8_lossy(porcelain).lines().any(|line| {
        let ignorable = legacy_layout
            && line.strip_prefix("?? ").is_some_and(|name| {
                name == "gru.log" || crate::commands::clean::is_gru_metadata_file(name)
            });
        !ignorable
    })
}

/// Whether a checkout is the legacy layout, where the Minion directory itself
/// is the checkout rather than its `checkout/` subdirectory.
pub(crate) fn is_legacy_checkout(checkout_path: &Path) -> bool {
    checkout_path.file_name().map_or(true, |n| n != "checkout")
}

/// Whether HEAD differs from the last tip this worktree integrated or pushed
/// for `branch`, in either direction: unpublished commits, or a rewind behind
/// the tip. Without a checkpoint it falls back to the remote-tracking ref, and
/// to `true` (assume different) when neither exists.
pub(crate) async fn head_differs_from_pushed_tip(
    worktree_path: &Path,
    branch: &str,
) -> Result<bool> {
    validate_branch_name(branch)?;
    let head = resolve_ref(worktree_path, "HEAD").await?;
    let remote = resolve_ref(worktree_path, &format!("refs/remotes/origin/{branch}")).await?;
    // HEAD at the remote-tracking tip is published, even when Gru's checkpoint
    // lags a push made by the primary agent or a human.
    if head.is_some() && head == remote {
        return Ok(false);
    }
    let base = match resolve_ref(worktree_path, &synced_ref(branch)).await? {
        Some(sha) => Some(sha),
        None => remote,
    };
    let Some(base) = base else {
        return Ok(true);
    };
    Ok(head.as_deref() != Some(base.as_str()))
}

/// Paths changed by the commits [`has_unpushed_commits`] would publish
/// (renames listed as a deletion plus an addition). Errors if there is no
/// pushed base to compare against.
pub(crate) async fn outgoing_changed_paths(
    worktree_path: &Path,
    branch: &str,
) -> Result<Vec<String>> {
    validate_branch_name(branch)?;
    let base = match resolve_ref(worktree_path, &synced_ref(branch)).await? {
        Some(sha) => Some(sha),
        None => resolve_ref(worktree_path, &format!("refs/remotes/origin/{branch}")).await?,
    }
    .context("No pushed base to compare outgoing commits against")?;
    let out = run_git_in(
        worktree_path,
        &["diff", "--name-only", "--no-renames", "-z", &base, "HEAD"],
    )
    .await?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff --name-only failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// Fetches `origin/<branch>` and returns its tip, or `None` if it doesn't exist.
#[cfg(test)]
async fn fetch_remote_tip(worktree_path: &Path, branch: &str) -> Result<Option<String>> {
    fetch_remote_branch(worktree_path, branch).await
}

/// Returns the commit HEAD points at.
pub(crate) async fn head_sha(worktree_path: &Path) -> Result<String> {
    resolve_ref(worktree_path, "HEAD")
        .await?
        .context("HEAD does not point at a commit")
}

/// Pulls commits that someone else pushed to `origin/<branch>` into HEAD.
///
/// Fetches the remote branch and compares it with the tip this worktree last
/// integrated (see [`synced_ref`]). If HEAD doesn't already contain it:
/// - if the remote was only fast-forwarded, rebases the local-only commits on
///   top of it ([`RemoteSync::Integrated`]);
/// - if the remote was rewritten (force-pushed) and HEAD has nothing beyond
///   what was last integrated, moves HEAD to the new tip
///   ([`RemoteSync::ResetToRemote`]) — replaying the old commits would undo
///   the rewrite;
/// - if the remote was rewritten and HEAD has local-only commits, returns an
///   error so a human can sort it out.
///
/// The first sync in a worktree has no record yet and falls back to the
/// shared tracking ref, which may already have moved; `gru adopt` syncs once
/// right after creating the worktree so the record exists from the start.
///
/// On rebase conflicts the rebase is aborted, the worktree is left as it was,
/// and an error is returned. Uncommitted changes are never discarded.
pub(crate) async fn sync_with_remote_branch(
    worktree_path: &Path,
    branch: &str,
) -> Result<RemoteSync> {
    // Never touch a worktree mid-rebase/merge/cherry-pick (e.g. an agent
    // resolving conflicts): our rebase would fail, and the `rebase --abort`
    // below would then throw away that operation and its resolution work.
    if let Some(op) = operation_in_progress(worktree_path).await? {
        anyhow::bail!(
            "A {op} is in progress in the worktree{}; not syncing with origin/{branch}",
            abandoned_operation_hint(op)
        );
    }
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let previous = match resolve_ref(worktree_path, &synced_ref(branch)).await? {
        Some(sha) => Some(sha),
        None => resolve_ref(worktree_path, &remote_ref).await?,
    };
    let Some(current) = fetch_remote_branch(worktree_path, branch).await? else {
        return Ok(RemoteSync::NoRemoteBranch);
    };

    // HEAD is exactly the remote tip: nothing to integrate, and nothing in
    // HEAD can have been dropped by the remote. Checked before the rewrite
    // test so a stale first-sync baseline can't turn this into an error.
    if head_sha(worktree_path).await? == current {
        record_synced(worktree_path, branch, &current).await?;
        return Ok(RemoteSync::UpToDate);
    }

    // Check for a rewrite first: if the author dropped commits, the new tip
    // is still an ancestor of HEAD, and "up to date" would keep (and later
    // push back) what they removed.
    let rewritten = match &previous {
        Some(prev) => !is_ancestor(worktree_path, prev, &current).await?,
        None => false,
    };
    let outcome = if rewritten {
        let prev = previous.as_deref().unwrap_or_default();
        if !is_ancestor(worktree_path, "HEAD", prev).await? {
            anyhow::bail!(
                "origin/{} was force-pushed while there are local commits not on the new \
                 tip. Not rebasing automatically, since that could bring back commits the \
                 author removed.",
                branch
            );
        }
        // `--keep` refuses rather than discarding uncommitted changes.
        let reset = run_git_in(worktree_path, &["reset", "--keep", &current]).await?;
        if !reset.status.success() {
            anyhow::bail!(
                "origin/{} was force-pushed, and moving to the new tip failed: {}",
                branch,
                String::from_utf8_lossy(&reset.stderr).trim()
            );
        }
        RemoteSync::ResetToRemote
    } else if is_ancestor(worktree_path, &current, "HEAD").await? {
        RemoteSync::UpToDate
    } else {
        // Rebase onto the exact SHA just fetched, not the shared tracking ref:
        // another worktree's fetch could move that ref to a newer tip, and
        // the checkpoint recorded below would then not match what HEAD
        // actually contains.
        let rebase = run_git_in(worktree_path, &["rebase", &current]).await?;
        if !rebase.status.success() {
            let _ = run_git_in(worktree_path, &["rebase", "--abort"]).await;
            anyhow::bail!(
                "Could not rebase local commits onto origin/{} (new commits were pushed \
                 to the branch and they conflict with local work): {}",
                branch,
                String::from_utf8_lossy(&rebase.stderr).trim()
            );
        }
        RemoteSync::Integrated
    };
    record_synced(worktree_path, branch, &current).await?;
    Ok(outcome)
}

/// Force-pushes a rebased HEAD to `origin/<branch>` without losing commits
/// someone else pushed or removed in the meantime.
///
/// `remote_before` is the remote tip fetched just before the rebase and
/// `pre_rebase_head` is HEAD at that point. The push is refused if:
/// - the remote had commits that weren't part of the rebase
///   (`remote_before` not in `pre_rebase_head`);
/// - the remote moved during the rebase, unless it only moved forward to
///   commits already in HEAD (another process pushed this same work). A
///   rewind or rewrite during the rebase is refused, since pushing would
///   restore what the author removed.
///
/// The lease names the exact SHA just checked, so a push that lands between
/// the check and our push is rejected by the server.
pub(crate) async fn force_push_rebased(
    worktree_path: &Path,
    branch: &str,
    remote_before: Option<&str>,
    pre_rebase_head: &str,
) -> Result<()> {
    if let Some(before) = remote_before {
        if !is_ancestor(worktree_path, before, pre_rebase_head).await? {
            anyhow::bail!(
                "origin/{} has commits that were not part of the rebase; not force-pushing \
                 over them.",
                branch
            );
        }
    }
    let target = format!("HEAD:refs/heads/{branch}");
    let current = fetch_remote_branch(worktree_path, branch).await?;
    let lease = match (&current, remote_before) {
        (None, None) => format!("--force-with-lease=refs/heads/{branch}:"),
        (None, Some(_)) => anyhow::bail!(
            "origin/{} was deleted during the rebase; not pushing.",
            branch
        ),
        (Some(sha), before) => {
            let unchanged = before == Some(sha.as_str());
            let moved_forward_to_ours = match before {
                Some(b) => {
                    is_ancestor(worktree_path, b, sha).await?
                        && is_ancestor(worktree_path, sha, "HEAD").await?
                }
                None => is_ancestor(worktree_path, sha, "HEAD").await?,
            };
            if !unchanged && !moved_forward_to_ours {
                anyhow::bail!(
                    "origin/{} changed during the rebase (new commits, or a rewind/rewrite by \
                     the author); not force-pushing over it.",
                    branch
                );
            }
            format!("--force-with-lease=refs/heads/{branch}:{sha}")
        }
    };
    let push = run_git_remote_in(worktree_path, &["push", &lease, "origin", &target]).await?;
    if !push.status.success() {
        anyhow::bail!(
            "git push {} failed: {}",
            lease,
            redact_credentials(String::from_utf8_lossy(&push.stderr).trim())
        );
    }
    // The remote now holds our rewrite; record it so the next sync doesn't
    // mistake it for someone else's force-push.
    let pushed = head_sha(worktree_path).await?;
    record_synced(worktree_path, branch, &pushed).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GhHostConfig, LabConfig};
    use std::env;

    fn default_hosts() -> HostRegistry {
        HostRegistry::from_config(&LabConfig::default())
    }

    fn hosts_with_ghe() -> HostRegistry {
        let mut config = LabConfig::default();
        config.github_hosts.insert(
            "ghe".to_string(),
            GhHostConfig {
                host: "ghe.example.com".to_string(),
                web_url: None,
                ..Default::default()
            },
        );
        HostRegistry::from_config(&config)
    }

    #[test]
    fn test_parse_remote_lines_dedupes_fetch_and_push() {
        let output = "origin\tgit@github.com:foo/bar.git (fetch)\n\
                      origin\tgit@github.com:foo/bar.git (push)\n\
                      upstream\thttps://github.com/up/bar.git (fetch)\n\
                      upstream\thttps://github.com/up/bar.git (push)\n";
        assert_eq!(
            parse_remote_lines(output),
            vec![
                (
                    "origin".to_string(),
                    "git@github.com:foo/bar.git".to_string()
                ),
                (
                    "upstream".to_string(),
                    "https://github.com/up/bar.git".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_github_remote_urls_puts_origin_first_and_drops_unknown_hosts() {
        let remotes = vec![
            ("fork".to_string(), "https://gitlab.com/x/y.git".to_string()),
            (
                "upstream".to_string(),
                "https://github.com/up/bar.git".to_string(),
            ),
            (
                "origin".to_string(),
                "git@github.com:foo/bar.git".to_string(),
            ),
        ];
        assert_eq!(
            github_remote_urls(&remotes, &default_hosts()),
            vec![
                "git@github.com:foo/bar.git".to_string(),
                "https://github.com/up/bar.git".to_string(),
            ]
        );
    }

    #[test]
    fn test_split_github_url_separates_port_from_host() {
        let parts = split_github_url("https://ghe.example.com:8443/foo/bar.git").unwrap();
        assert_eq!(parts.host, "ghe.example.com");
        assert_eq!(parts.port, Some("8443"));
    }

    #[test]
    fn test_split_github_url_rejects_bracketed_ipv6_literal() {
        // Documents the out-of-scope behavior: rejected, never truncated at
        // the wrong colon.
        assert!(split_github_url("https://[2001:db8::1]:8443/foo/bar.git").is_none());
    }

    #[test]
    fn test_split_github_url_rejects_non_numeric_port() {
        assert!(split_github_url("https://ghe.example.com:https/foo/bar.git").is_none());
        assert!(split_github_url("https://ghe.example.com:/foo/bar.git").is_none());
    }

    #[test]
    fn test_parse_github_remote_is_case_insensitive() {
        let (host, owner, repo) =
            parse_github_remote("https://GitHub.COM/Foo/Bar.git", &default_hosts()).unwrap();
        assert_eq!(host, "github.com");
        assert_eq!(owner, "Foo");
        assert_eq!(repo, "Bar");
    }

    #[test]
    fn test_parse_github_remote_drops_port_from_host() {
        // Host identity must stay portless — a ported host here is what
        // corrupted `daemon.repos` entries in the first place.
        let (host, owner, repo) = parse_github_remote(
            "https://ghe.example.com:8443/foo/bar.git",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(host, "ghe.example.com");
        assert_eq!(owner, "foo");
        assert_eq!(repo, "bar");
    }

    #[test]
    fn test_remote_gh_host_keeps_port() {
        assert_eq!(
            remote_gh_host(
                "https://ghe.example.com:8443/foo/bar.git",
                &hosts_with_ghe()
            ),
            Some("ghe.example.com:8443".to_string())
        );
    }

    #[test]
    fn test_remote_gh_host_drops_scheme_default_port() {
        assert_eq!(
            remote_gh_host("https://github.com:443/foo/bar.git", &default_hosts()),
            Some("github.com".to_string())
        );
        assert_eq!(
            remote_gh_host("http://ghe.example.com:80/foo/bar.git", &hosts_with_ghe()),
            Some("ghe.example.com".to_string())
        );
        // 443 on plain HTTP is not that scheme's default, so it is a real port.
        assert_eq!(
            remote_gh_host("http://ghe.example.com:443/foo/bar.git", &hosts_with_ghe()),
            Some("ghe.example.com:443".to_string())
        );
    }

    #[test]
    fn test_remote_gh_host_without_port() {
        assert_eq!(
            remote_gh_host("git@ghe.example.com:foo/bar.git", &hosts_with_ghe()),
            Some("ghe.example.com".to_string())
        );
    }

    #[test]
    fn test_remote_gh_host_canonicalizes_web_url_and_drops_its_port() {
        // The port belonged to the web UI, not the API host.
        assert_eq!(
            remote_gh_host(
                "https://github.netflix.net:8443/foo/bar.git",
                &hosts_with_web_url()
            ),
            Some("git.netflix.net".to_string())
        );
    }

    #[test]
    fn test_remote_gh_host_unknown_host_is_none() {
        assert_eq!(
            remote_gh_host("https://gitlab.com/foo/bar.git", &default_hosts()),
            None
        );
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

    #[test]
    fn test_parse_symref_head_standard() {
        let output = "ref: refs/heads/main\tHEAD\n0123abcd\tHEAD\n";
        assert_eq!(
            parse_symref_head(output),
            Some("refs/heads/main".to_string())
        );
    }

    #[test]
    fn test_parse_symref_head_master() {
        let output = "ref: refs/heads/master\tHEAD\n";
        assert_eq!(
            parse_symref_head(output),
            Some("refs/heads/master".to_string())
        );
    }

    #[test]
    fn test_parse_symref_head_missing() {
        let output = "0123abcd\tHEAD\n";
        assert_eq!(parse_symref_head(output), None);
    }

    #[test]
    fn test_parse_symref_head_empty() {
        assert_eq!(parse_symref_head(""), None);
    }

    #[test]
    fn test_parse_symref_head_rejects_non_heads_namespace() {
        let output = "ref: refs/tags/v1.0\tHEAD\n";
        assert_eq!(parse_symref_head(output), None);
    }

    #[test]
    fn test_parse_symref_head_rejects_bare_heads_prefix() {
        let output = "ref: refs/heads/\tHEAD\n";
        assert_eq!(parse_symref_head(output), None);
    }

    #[test]
    fn test_parse_github_remote_https() {
        let result =
            parse_github_remote("https://github.com/owner/repo.git", &default_hosts()).unwrap();
        assert_eq!(result.0, "github.com");
        assert_eq!(result.1, "owner");
        assert_eq!(result.2, "repo");
    }

    #[test]
    fn test_parse_github_remote_https_without_git_extension() {
        let result =
            parse_github_remote("https://github.com/owner/repo", &default_hosts()).unwrap();
        assert_eq!(result.0, "github.com");
        assert_eq!(result.1, "owner");
        assert_eq!(result.2, "repo");
    }

    #[test]
    fn test_parse_github_remote_ssh() {
        let result =
            parse_github_remote("git@github.com:owner/repo.git", &default_hosts()).unwrap();
        assert_eq!(result.0, "github.com");
        assert_eq!(result.1, "owner");
        assert_eq!(result.2, "repo");
    }

    #[test]
    fn test_parse_github_remote_ssh_without_git_extension() {
        let result = parse_github_remote("git@github.com:owner/repo", &default_hosts()).unwrap();
        assert_eq!(result.0, "github.com");
        assert_eq!(result.1, "owner");
        assert_eq!(result.2, "repo");
    }

    #[test]
    fn test_parse_github_remote_ghe_https() {
        let result = parse_github_remote(
            "https://ghe.example.com/netflix/service.git",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.0, "ghe.example.com");
        assert_eq!(result.1, "netflix");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_ghe_ssh() {
        let result =
            parse_github_remote("git@ghe.example.com:netflix/service.git", &hosts_with_ghe())
                .unwrap();
        assert_eq!(result.0, "ghe.example.com");
        assert_eq!(result.1, "netflix");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_rejects_non_github() {
        let result = parse_github_remote("https://gitlab.com/owner/repo.git", &default_hosts());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Not a GitHub URL"));
    }

    #[test]
    fn test_parse_github_remote_rejects_unconfigured_host() {
        // ghe.example.com not in default hosts
        let result =
            parse_github_remote("https://ghe.example.com/owner/repo.git", &default_hosts());
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_github_remote_rejects_invalid_format() {
        let result = parse_github_remote("https://github.com/incomplete", &default_hosts());
        assert!(result.is_err());
    }

    /// Convenience wrapper around `url_matches_any_host` so tests can pass a
    /// `HostRegistry` directly rather than building the URL-host slice.
    fn is_github_url(url: &str, registry: &HostRegistry) -> bool {
        url_matches_any_host(url, &registry.all_url_hosts())
    }

    #[test]
    fn test_is_github_url() {
        let hosts = default_hosts();
        // Valid GitHub URLs
        assert!(is_github_url("https://github.com/owner/repo.git", &hosts));
        assert!(is_github_url("http://github.com/owner/repo.git", &hosts));
        assert!(is_github_url("git@github.com:owner/repo.git", &hosts));

        // Invalid - not GitHub
        assert!(!is_github_url("https://gitlab.com/owner/repo.git", &hosts));

        // Invalid - security: malicious URLs that contain "github.com" but aren't GitHub
        assert!(!is_github_url(
            "https://evil.com/github.com/malware.git",
            &hosts
        ));
        assert!(!is_github_url(
            "https://github.com.attacker.com/repo.git",
            &hosts
        ));
        assert!(!is_github_url(
            "user@attacker.com:github.com:malware.git",
            &hosts
        ));
    }

    #[test]
    fn test_is_github_url_with_ghe() {
        let hosts = hosts_with_ghe();
        assert!(is_github_url(
            "https://ghe.example.com/owner/repo.git",
            &hosts
        ));
        assert!(is_github_url("git@ghe.example.com:owner/repo.git", &hosts));
    }

    #[test]
    fn test_is_github_url_recognizes_web_url_host() {
        let hosts = hosts_with_web_url();
        // Both the API host and the web UI host are recognized
        assert!(is_github_url(
            "https://git.netflix.net/corp/repo.git",
            &hosts
        ));
        assert!(is_github_url(
            "https://github.netflix.net/corp/repo.git",
            &hosts
        ));
        assert!(is_github_url(
            "git@github.netflix.net:corp/repo.git",
            &hosts
        ));
    }

    #[test]
    fn test_parse_github_remote_web_url_maps_to_api_host() {
        // HTTPS URL using the web UI host should resolve to the API host
        let result = parse_github_remote(
            "https://github.netflix.net/corp/service.git",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.0, "git.netflix.net");
        assert_eq!(result.1, "corp");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_api_host_still_works_with_web_url_config() {
        // API host continues to work when web_url is also configured
        let result = parse_github_remote(
            "https://git.netflix.net/corp/service.git",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.0, "git.netflix.net");
        assert_eq!(result.1, "corp");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_ssh_web_url_maps_to_api_host() {
        let result = parse_github_remote(
            "git@github.netflix.net:corp/service.git",
            &hosts_with_web_url(),
        )
        .unwrap();
        assert_eq!(result.0, "git.netflix.net");
        assert_eq!(result.1, "corp");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_https_with_explicit_port() {
        // Self-hosted GHE behind a non-standard port must still resolve.
        let result = parse_github_remote(
            "https://ghe.example.com:8443/netflix/service.git",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.0, "ghe.example.com");
        assert_eq!(result.1, "netflix");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_parse_github_remote_http_scheme() {
        let result = parse_github_remote(
            "http://ghe.example.com/netflix/service.git",
            &hosts_with_ghe(),
        )
        .unwrap();
        assert_eq!(result.0, "ghe.example.com");
        assert_eq!(result.1, "netflix");
        assert_eq!(result.2, "service");
    }

    #[test]
    fn test_is_github_url_accepts_explicit_port() {
        let hosts = hosts_with_ghe();
        assert!(is_github_url(
            "https://ghe.example.com:8443/owner/repo.git",
            &hosts
        ));
    }

    #[test]
    fn test_is_github_url_rejects_userinfo() {
        // URLs with HTTP userinfo (user@host) are out of scope.
        let hosts = default_hosts();
        assert!(!is_github_url(
            "https://user@github.com/owner/repo.git",
            &hosts
        ));
    }

    // --- split_github_url unit tests ---

    #[test]
    fn test_split_github_url_https_no_port() {
        let parts = split_github_url("https://github.com/owner/repo.git").unwrap();
        assert_eq!(parts.scheme, GitUrlScheme::Https);
        assert_eq!(parts.host, "github.com");
        assert_eq!(parts.rest, "/owner/repo.git");
    }

    #[test]
    fn test_split_github_url_https_with_port() {
        let parts = split_github_url("https://ghe.example.com:8443/owner/repo").unwrap();
        assert_eq!(parts.scheme, GitUrlScheme::Https);
        assert_eq!(parts.host, "ghe.example.com");
        assert_eq!(parts.rest, "/owner/repo");
    }

    #[test]
    fn test_split_github_url_http_scheme() {
        let parts = split_github_url("http://github.com/owner/repo").unwrap();
        assert_eq!(parts.scheme, GitUrlScheme::Http);
        assert_eq!(parts.host, "github.com");
    }

    #[test]
    fn test_split_github_url_ssh() {
        let parts = split_github_url("git@github.com:owner/repo.git").unwrap();
        assert_eq!(parts.scheme, GitUrlScheme::Ssh);
        assert_eq!(parts.host, "github.com");
        assert_eq!(parts.rest, "owner/repo.git");
    }

    #[test]
    fn test_split_github_url_host_only() {
        let parts = split_github_url("https://github.com").unwrap();
        assert_eq!(parts.host, "github.com");
        assert_eq!(parts.rest, "");
    }

    #[test]
    fn test_split_github_url_rejects_userinfo() {
        assert!(split_github_url("https://user@github.com/owner/repo").is_none());
        assert!(split_github_url("https://user:pw@github.com/owner/repo").is_none());
    }

    #[test]
    fn test_split_github_url_rejects_unsupported_scheme() {
        assert!(split_github_url("ftp://github.com/x").is_none());
        assert!(split_github_url("github.com/x").is_none());
    }

    #[test]
    fn test_split_github_url_rejects_empty_host() {
        assert!(split_github_url("https:///owner/repo").is_none());
        assert!(split_github_url("git@:owner/repo").is_none());
    }

    #[test]
    fn test_parse_porcelain_worktrees_basic() {
        let output = "worktree /repos/owner_repo.git\nHEAD abc123\nbare\n\nworktree /work/issue-36\nHEAD def456\nbranch refs/heads/issue-36\n\n";
        let entries = parse_porcelain_worktrees(output);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, PathBuf::from("/repos/owner_repo.git"));
        assert_eq!(entries[0].branch, None); // bare entry has no branch
        assert_eq!(entries[1].path, PathBuf::from("/work/issue-36"));
        assert_eq!(entries[1].branch.as_deref(), Some("issue-36"));
    }

    #[test]
    fn test_parse_porcelain_worktrees_no_trailing_newline() {
        let output = "worktree /work/feature\nHEAD abc123\nbranch refs/heads/feature-branch";
        let entries = parse_porcelain_worktrees(output);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("/work/feature"));
        assert_eq!(entries[0].branch.as_deref(), Some("feature-branch"));
    }

    #[test]
    fn test_parse_porcelain_worktrees_detached_head() {
        let output = "worktree /work/detached\nHEAD abc123\ndetached\n\n";
        let entries = parse_porcelain_worktrees(output);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("/work/detached"));
        assert_eq!(entries[0].branch, None);
    }

    #[test]
    fn test_parse_porcelain_worktrees_empty_output() {
        let entries = parse_porcelain_worktrees("");
        assert!(entries.is_empty());
    }

    #[test]
    fn test_parse_porcelain_worktrees_crlf() {
        let output = "worktree /work/issue-1\r\nHEAD abc123\r\nbranch refs/heads/issue-1\r\n\r\n";
        let entries = parse_porcelain_worktrees(output);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("/work/issue-1"));
        assert_eq!(entries[0].branch.as_deref(), Some("issue-1"));
    }

    #[test]
    fn test_git_repo_new() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/repo.git"),
        );
        assert_eq!(repo.owner, "owner");
        assert_eq!(repo.repo, "repo");
        assert_eq!(repo.host, "github.com");
        assert_eq!(repo.bare_path, PathBuf::from("/tmp/repo.git"));
    }

    #[tokio::test]
    async fn test_create_worktree_fails_without_bare_repo() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/nonexistent-bare-repo.git"),
        );
        let result = repo
            .create_worktree("test-branch", Path::new("/tmp/test-worktree"))
            .await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Bare repository does not exist"));
    }

    #[tokio::test]
    async fn test_create_worktree_rejects_empty_branch_name() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/test-repo.git"),
        );
        let result = repo
            .create_worktree("", Path::new("/tmp/test-worktree"))
            .await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Branch name cannot be empty"));
    }

    #[tokio::test]
    async fn test_create_worktree_rejects_branch_starting_with_dash() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/test-repo.git"),
        );
        let result = repo
            .create_worktree("-branch", Path::new("/tmp/test-worktree"))
            .await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Branch name cannot start with '-'"));
    }

    #[tokio::test]
    async fn test_create_worktree_rejects_invalid_branch_names() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/test-repo.git"),
        );

        // Test various invalid branch names
        let invalid_names = vec![
            "branch..name",
            "branch@{name",
            "branch\\name",
            "branch.",
            "branch.lock",
        ];

        for name in invalid_names {
            let result = repo
                .create_worktree(name, Path::new("/tmp/test-worktree"))
                .await;
            assert!(
                result.is_err(),
                "Expected '{}' to be rejected as invalid",
                name
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid branch name"),
                "Expected error message about invalid branch name for '{}'",
                name
            );
        }
    }

    #[tokio::test]
    async fn test_find_worktree_for_branch_fails_without_bare_repo() {
        let repo = GitRepo::new(
            "owner",
            "repo",
            "github.com",
            PathBuf::from("/tmp/nonexistent-bare-repo.git"),
        );
        let result = repo.find_worktree_for_branch("test-branch").await;

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Bare repository does not exist"));
    }

    /// Verify that fetch_default_branch_for_worktree() never returns Err, even when
    /// the underlying git fetch fails. A fetch failure should warn but not block
    /// Minion startup (the acceptance criterion from issue #790).
    #[tokio::test]
    async fn test_fetch_default_branch_for_worktree_is_not_fatal_on_failure() {
        // Point at a temp dir that is not a git repo — git fetch will fail
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = GitRepo::new("owner", "repo", "github.com", temp_dir.path().to_path_buf());

        // Must succeed (Ok) even though git fetch will fail in a non-repo directory
        let result = repo.fetch_default_branch_for_worktree().await;
        assert!(
            result.is_ok(),
            "fetch_default_branch_for_worktree should never return Err — got: {:?}",
            result
        );
    }

    /// Creates a git Command with GIT_DIR/GIT_WORK_TREE/GIT_INDEX_FILE cleared
    /// so tests work correctly even when run from a pre-commit hook.
    fn clean_git_cmd() -> Command {
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        cmd
    }

    /// Also guards against an inherited `GIT_DIR`: when this runs from the
    /// pre-commit hook, `GIT_DIR` points at the gru repo itself.
    #[tokio::test]
    async fn test_origin_url_in_reads_the_given_checkout() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://ghe.corp.com/org/svc.git",
            ],
        ] {
            let out = clean_git_cmd()
                .arg("-C")
                .arg(dir)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
        }
        assert_eq!(
            origin_url_in(dir).await.unwrap(),
            "https://ghe.corp.com/org/svc.git"
        );

        let not_repo = tempfile::tempdir().unwrap();
        assert!(origin_url_in(not_repo.path()).await.is_err());
    }

    #[tokio::test]
    async fn test_configure_hooks_sets_hooks_path_when_githooks_exists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path();

        // Initialize a git repo
        let init_output = clean_git_cmd()
            .arg("-C")
            .arg(dir)
            .arg("init")
            .output()
            .await
            .unwrap();
        assert!(
            init_output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init_output.stderr)
        );

        // Create .githooks directory
        std::fs::create_dir_all(dir.join(".githooks")).unwrap();

        // Run configure_hooks
        let result = configure_hooks(dir).await;
        assert!(result.is_ok(), "configure_hooks failed: {:?}", result);

        // Verify core.hooksPath was set locally
        let output = clean_git_cmd()
            .arg("-C")
            .arg(dir)
            .arg("config")
            .arg("--local")
            .arg("core.hooksPath")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "git config --local core.hooksPath failed: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            ".githooks",
            "unexpected core.hooksPath value"
        );
    }

    #[tokio::test]
    async fn test_configure_hooks_skips_when_no_githooks_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path();

        // Initialize a git repo (no .githooks directory)
        let init_output = clean_git_cmd()
            .arg("-C")
            .arg(dir)
            .arg("init")
            .output()
            .await
            .unwrap();
        assert!(
            init_output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init_output.stderr)
        );

        // Run configure_hooks — should be a no-op
        let result = configure_hooks(dir).await;
        assert!(result.is_ok(), "configure_hooks failed: {:?}", result);

        // Verify core.hooksPath was NOT set locally
        let output = clean_git_cmd()
            .arg("-C")
            .arg(dir)
            .arg("config")
            .arg("--local")
            .arg("core.hooksPath")
            .output()
            .await
            .unwrap();
        assert!(
            !output.status.success(),
            "core.hooksPath should not be set locally when .githooks doesn't exist"
        );
    }

    #[test]
    fn test_redact_credentials_removes_credential_helper() {
        let input = "fatal: could not read Username for 'https://github.com': credential.helper=!f() { echo username=oauth2; echo password='ghp_secret123'; }; f";
        let result = redact_credentials(input);
        assert!(
            !result.contains("ghp_secret123"),
            "Token should be redacted from output"
        );
        assert!(
            result.contains("credential.helper=<REDACTED>"),
            "Should contain redacted placeholder"
        );
    }

    #[test]
    fn test_redact_credentials_preserves_safe_output() {
        let input = "fatal: repository 'https://github.com/owner/repo.git' not found";
        let result = redact_credentials(input);
        assert_eq!(result, input, "Safe output should be unchanged");
    }

    #[test]
    fn test_redact_credentials_handles_multiline() {
        let input = "line 1\ncredential.helper=!secret stuff\nline 3";
        let result = redact_credentials(input);
        assert!(
            !result.contains("secret stuff"),
            "Secret should be redacted"
        );
        assert!(result.contains("line 1"), "Non-secret lines preserved");
        assert!(result.contains("line 3"), "Non-secret lines preserved");
    }

    #[test]
    fn test_git_command_with_auth_no_token() {
        let auth = git_command_with_auth(None).unwrap();
        assert!(
            auth._askpass_file.is_none(),
            "No askpass file should be created without a token"
        );
    }

    #[test]
    fn test_git_command_with_auth_with_token() {
        let auth = git_command_with_auth(Some("test-token-123")).unwrap();
        assert!(
            auth._askpass_file.is_some(),
            "Askpass file should be created with a token"
        );
        let file = auth._askpass_file.as_ref().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = file.as_file().metadata().unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o700,
                0o700,
                "Askpass script should be executable"
            );
        }
        // Script should reference the env var, NOT contain the actual token
        let content = std::fs::read_to_string(file.path()).unwrap();
        assert!(
            content.contains("GRU_ASKPASS_TOKEN"),
            "Askpass script should reference the env var"
        );
        assert!(
            !content.contains("test-token-123"),
            "Askpass script must NOT contain the raw token"
        );
        assert!(
            content.starts_with("#!/bin/sh"),
            "Askpass script should be a shell script"
        );
    }

    // Integration tests that actually clone a repository
    // These are marked with #[ignore] and should be run explicitly with:
    // cargo test git_operations -- --ignored
    //
    // Note: This test will use GRU_GITHUB_TOKEN if set, otherwise it will
    // fall back to system git credentials (SSH keys, credential helpers, etc.)
    #[tokio::test]
    #[ignore]
    async fn test_git_operations_integration() {
        use std::fs;

        let temp_dir = env::temp_dir();
        let bare_path = temp_dir.join("test-gru-bare.git");
        let worktree_path = temp_dir.join("test-gru-worktree");

        // Clean up any existing test directories
        let _ = fs::remove_dir_all(&bare_path);
        let _ = fs::remove_dir_all(&worktree_path);

        // Test cloning a real repository (using the gru repo itself)
        let repo = GitRepo::new("fotoetienne", "gru", "github.com", bare_path.clone());

        // Test ensure_bare_clone (first time - should clone)
        let result = repo.ensure_bare_clone().await;
        assert!(
            result.is_ok(),
            "Failed to clone bare repository: {:?}",
            result
        );
        assert!(bare_path.exists(), "Bare repository was not created");

        // Verify origin/HEAD was set during clone
        let origin_head = Command::new("git")
            .arg("-C")
            .arg(&bare_path)
            .args(["symbolic-ref", "refs/remotes/origin/HEAD"])
            .output()
            .await
            .expect("Failed to check origin/HEAD");
        assert!(
            origin_head.status.success(),
            "refs/remotes/origin/HEAD should be set after bare clone"
        );
        let origin_head_ref = String::from_utf8_lossy(&origin_head.stdout);
        assert!(
            origin_head_ref.trim().starts_with("refs/remotes/origin/"),
            "origin/HEAD should point to a valid remote ref, got: {}",
            origin_head_ref.trim()
        );

        // Test ensure_bare_clone (second time - should fetch)
        let result = repo.ensure_bare_clone().await;
        assert!(
            result.is_ok(),
            "Failed to fetch in existing repository: {:?}",
            result
        );

        // Test create_worktree
        let result = repo.create_worktree("test-branch", &worktree_path).await;
        assert!(result.is_ok(), "Failed to create worktree: {:?}", result);
        assert!(worktree_path.exists(), "Worktree was not created");

        // Verify the worktree has the correct branch
        let branch_check = Command::new("git")
            .arg("-C")
            .arg(&worktree_path)
            .arg("branch")
            .arg("--show-current")
            .output()
            .await
            .expect("Failed to check branch");

        let branch_name = String::from_utf8_lossy(&branch_check.stdout);
        assert_eq!(branch_name.trim(), "test-branch");

        // Test find_worktree_for_branch - should find the worktree we just created
        let result = repo.find_worktree_for_branch("test-branch").await;
        assert!(
            result.is_ok(),
            "Failed to find worktree for branch: {:?}",
            result
        );
        assert_eq!(
            result.unwrap(),
            Some(worktree_path.clone()),
            "Found worktree path should match the created worktree"
        );

        // Test find_worktree_for_branch with non-existent branch
        let result = repo.find_worktree_for_branch("nonexistent-branch").await;
        assert!(
            result.is_ok(),
            "find_worktree_for_branch should not error for non-existent branch"
        );
        assert_eq!(
            result.unwrap(),
            None,
            "Should return None for non-existent branch"
        );

        // Clean up worktree using git directly
        let cleanup_output = Command::new("git")
            .arg("-C")
            .arg(&bare_path)
            .arg("worktree")
            .arg("remove")
            .arg(&worktree_path)
            .output()
            .await
            .expect("Failed to execute git worktree remove");
        assert!(
            cleanup_output.status.success(),
            "Failed to cleanup worktree"
        );

        // Test find_worktree_for_branch after cleanup - should return None
        let result = repo.find_worktree_for_branch("test-branch").await;
        assert!(
            result.is_ok(),
            "find_worktree_for_branch should not error after cleanup"
        );
        assert_eq!(
            result.unwrap(),
            None,
            "Should return None after worktree is cleaned up"
        );

        // Clean up test directories
        let _ = fs::remove_dir_all(&bare_path);
        let _ = fs::remove_dir_all(&worktree_path);
    }

    /// Verifies that `ensure_bare_clone` rewrites `remote.origin.fetch` to the
    /// `refs/remotes/origin/*` convention when called on a bare repo that still
    /// has the legacy `+refs/heads/*:refs/heads/*` mapping.
    ///
    /// Uses a fully local setup (no network): a "source" bare repo with a real
    /// branch is created, a "clone" bare repo is set up pointing at it, the old
    /// refmap is planted on the clone, and then `ensure_bare_clone` is called.
    /// Because the local source is reachable, the fetch inside `ensure_bare_clone`
    /// also succeeds, exercising the full code path.
    #[tokio::test]
    #[ignore = "local only: no network required, but requires git binary"]
    async fn test_ensure_bare_clone_migrates_fetch_refspec() {
        use tokio::process::Command;

        // Use tempfile::tempdir() for a unique, auto-cleaned directory so
        // concurrent runs or leftover directories don't cause collisions.
        let tmp = tempfile::tempdir().expect("create temp dir");
        let work_path = tmp.path().join("work");
        let source_path = tmp.path().join("source.git");
        let clone_path = tmp.path().join("clone.git");

        // Create a working directory with an initial commit so the source bare
        // repo has at least one branch (required for a successful fetch later).
        Command::new("git")
            .args(["init"])
            .arg(&work_path)
            .output()
            .await
            .expect("git init failed");
        for (k, v) in [("user.email", "test@test.com"), ("user.name", "Test")] {
            Command::new("git")
                .arg("-C")
                .arg(&work_path)
                .args(["config", k, v])
                .output()
                .await
                .expect("git config failed");
        }
        Command::new("git")
            .arg("-C")
            .arg(&work_path)
            .args(["commit", "--allow-empty", "-m", "init"])
            .output()
            .await
            .expect("git commit failed");

        // Create the "source" bare repo from the working directory.
        Command::new("git")
            .args(["clone", "--bare"])
            .arg(&work_path)
            .arg(&source_path)
            .output()
            .await
            .expect("git clone --bare failed");

        // Create the "clone" bare repo from the source.
        Command::new("git")
            .args(["clone", "--bare"])
            .arg(&source_path)
            .arg(&clone_path)
            .output()
            .await
            .expect("git clone --bare (clone) failed");

        // Plant the legacy refmap on the clone to simulate a pre-fix repo.
        Command::new("git")
            .arg("-C")
            .arg(&clone_path)
            .args([
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/heads/*",
            ])
            .output()
            .await
            .expect("git config failed");

        // Pre-condition: verify old refmap is set.
        let before = Command::new("git")
            .arg("-C")
            .arg(&clone_path)
            .args(["config", "remote.origin.fetch"])
            .output()
            .await
            .expect("git config read failed");
        assert_eq!(
            String::from_utf8_lossy(&before.stdout).trim(),
            "+refs/heads/*:refs/heads/*",
            "pre-condition: old refmap should be set before calling ensure_bare_clone"
        );

        // Call ensure_bare_clone — this should migrate the refmap.
        let repo = GitRepo::new(
            "test-owner",
            "test-repo",
            "github.example.com",
            clone_path.clone(),
        );
        let result = repo.ensure_bare_clone().await;
        assert!(
            result.is_ok(),
            "ensure_bare_clone should succeed on a local repo: {:?}",
            result
        );

        // Post-condition: refmap must be updated.
        let after = Command::new("git")
            .arg("-C")
            .arg(&clone_path)
            .args(["config", "remote.origin.fetch"])
            .output()
            .await
            .expect("git config read failed");
        assert_eq!(
            String::from_utf8_lossy(&after.stdout).trim(),
            "+refs/heads/*:refs/remotes/origin/*",
            "fetch refspec should be updated to refs/remotes/origin/* after ensure_bare_clone"
        );
        // `tmp` drops here, cleaning up all directories automatically.
    }

    /// Runs a git command synchronously in `dir`, panicking on failure.
    fn git_ok(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .expect("git failed to spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Creates a bare `origin` with a `feature` branch and two clones of it:
    /// `mine` (the Minion's checkout) and `theirs` (the PR author's checkout).
    fn setup_shared_branch(dir: &Path) -> (PathBuf, PathBuf) {
        let bare = dir.join("origin.git");
        git_ok(
            dir,
            &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        let mut clones = Vec::new();
        for name in ["theirs", "mine"] {
            let wt = dir.join(name);
            std::fs::create_dir_all(&wt).unwrap();
            git_ok(&wt, &["init", "-b", "main"]);
            git_ok(&wt, &["config", "user.email", "t@t"]);
            git_ok(&wt, &["config", "user.name", "t"]);
            git_ok(&wt, &["remote", "add", "origin", bare.to_str().unwrap()]);
            clones.push(wt);
        }
        let theirs = clones[0].clone();
        let mine = clones[1].clone();
        std::fs::write(theirs.join("base.txt"), "base").unwrap();
        git_ok(&theirs, &["add", "."]);
        git_ok(&theirs, &["commit", "-m", "base"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);
        git_ok(&mine, &["fetch", "origin"]);
        git_ok(&mine, &["checkout", "-b", "feature", "origin/feature"]);
        (mine, theirs)
    }

    fn log_subjects(dir: &Path) -> Vec<String> {
        let out = std::process::Command::new("git")
            .args(["log", "--format=%s"])
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(String::from)
            .collect()
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_up_to_date() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::UpToDate);
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_missing_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        let result = sync_with_remote_branch(&mine, "no-such-branch")
            .await
            .unwrap();
        assert_eq!(result, RemoteSync::NoRemoteBranch);
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_preserves_other_authors_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());

        // The PR author pushes a new commit while the Minion has a local fix.
        std::fs::write(theirs.join("theirs.txt"), "theirs").unwrap();
        git_ok(&theirs, &["add", "."]);
        git_ok(&theirs, &["commit", "-m", "author commit"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);

        std::fs::write(mine.join("mine.txt"), "mine").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion fix"]);

        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::Integrated);
        assert_eq!(
            log_subjects(&mine),
            vec!["minion fix", "author commit", "base"]
        );

        // A plain (non-force) push now fast-forwards without losing anything.
        git_ok(&mine, &["push", "origin", "HEAD:refs/heads/feature"]);
    }

    /// Rewrites `feature` on the remote from `theirs` (amend + force-push).
    fn force_push_rewrite(theirs: &Path) {
        git_ok(theirs, &["fetch", "origin"]);
        git_ok(theirs, &["reset", "--hard", "origin/feature"]);
        std::fs::write(theirs.join("base.txt"), "amended").unwrap();
        git_ok(theirs, &["commit", "-a", "--amend", "-m", "base amended"]);
        git_ok(
            theirs,
            &["push", "--force", "origin", "HEAD:refs/heads/feature"],
        );
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_follows_force_push_without_local_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        force_push_rewrite(&theirs);

        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::ResetToRemote);
        // The old "base" commit is not replayed on top of the rewrite.
        assert_eq!(log_subjects(&mine), vec!["base amended"]);
    }

    #[tokio::test]
    async fn test_sync_detects_force_push_after_shared_tracking_ref_moved() {
        // Another process (lab, another Minion) fetches into the shared
        // tracking ref after the author's force-push but before this sync.
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        assert_eq!(
            sync_with_remote_branch(&mine, "feature").await.unwrap(),
            RemoteSync::UpToDate
        );
        std::fs::write(theirs.join("extra.txt"), "x").unwrap();
        git_ok(&theirs, &["add", "."]);
        git_ok(&theirs, &["commit", "-m", "author commit to drop"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);
        assert_eq!(
            sync_with_remote_branch(&mine, "feature").await.unwrap(),
            RemoteSync::Integrated
        );

        // The author drops that commit and force-pushes; someone else fetches.
        git_ok(&theirs, &["reset", "--hard", "HEAD~1"]);
        git_ok(
            &theirs,
            &["push", "--force", "origin", "HEAD:refs/heads/feature"],
        );
        git_ok(&mine, &["fetch", "origin"]);

        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::ResetToRemote);
        assert_eq!(log_subjects(&mine), vec!["base"]);
    }

    #[tokio::test]
    async fn test_sync_refuses_after_shared_ref_moved_with_local_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        std::fs::write(mine.join("mine.txt"), "mine").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion fix"]);
        force_push_rewrite(&theirs);
        git_ok(&mine, &["fetch", "origin"]);

        assert!(sync_with_remote_branch(&mine, "feature").await.is_err());
        assert_eq!(log_subjects(&mine), vec!["minion fix", "base"]);
    }

    #[tokio::test]
    async fn test_sync_after_own_force_push_is_not_a_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        let remote = fetch_remote_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);
        force_push_rebased(&mine, "feature", remote.as_deref(), &from)
            .await
            .unwrap();

        // The author pulls the rebase and pushes on top; the Minion has a local fix.
        git_ok(&theirs, &["fetch", "origin"]);
        git_ok(&theirs, &["checkout", "-B", "feature", "origin/feature"]);
        std::fs::write(theirs.join("theirs.txt"), "t").unwrap();
        git_ok(&theirs, &["add", "."]);
        git_ok(&theirs, &["commit", "-m", "author commit"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);
        std::fs::write(mine.join("mine.txt"), "m").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion fix"]);

        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::Integrated);
        assert_eq!(log_subjects(&mine)[..2], ["minion fix", "author commit"]);
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_refuses_force_push_with_local_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        std::fs::write(mine.join("mine.txt"), "mine").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion fix"]);
        force_push_rewrite(&theirs);

        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(format!("{:#}", err).contains("force-pushed"));
        assert_eq!(log_subjects(&mine), vec!["minion fix", "base"]);
    }

    /// Rebases `mine` onto a new commit on `main`, the way auto-rebase does.
    fn rebase_onto_new_main(mine: &Path, theirs: &Path) {
        std::fs::write(theirs.join("main.txt"), "main").unwrap();
        git_ok(theirs, &["checkout", "-b", "main-work", "main"]);
        git_ok(theirs, &["add", "."]);
        git_ok(theirs, &["commit", "-m", "main commit"]);
        git_ok(theirs, &["push", "origin", "HEAD:refs/heads/main"]);
        git_ok(theirs, &["checkout", "main"]);
        git_ok(mine, &["fetch", "origin"]);
        git_ok(mine, &["rebase", "origin/main"]);
    }

    #[tokio::test]
    async fn test_force_push_rebased_pushes_when_remote_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        let remote = fetch_remote_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);

        force_push_rebased(&mine, "feature", remote.as_deref(), &from)
            .await
            .unwrap();
        let head = resolve_ref(&mine, "HEAD").await.unwrap();
        let remote = fetch_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(head, remote);
    }

    #[tokio::test]
    async fn test_force_push_rebased_refuses_when_author_pushed_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        let before = fetch_remote_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);

        // The author pushes to the PR branch while the rebase is in progress.
        git_ok(&theirs, &["fetch", "origin"]);
        git_ok(&theirs, &["checkout", "-B", "feature", "origin/feature"]);
        std::fs::write(theirs.join("late.txt"), "late").unwrap();
        git_ok(&theirs, &["add", "."]);
        git_ok(&theirs, &["commit", "-m", "late author commit"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);
        let author_tip = resolve_ref(&theirs, "HEAD").await.unwrap();

        let err = force_push_rebased(&mine, "feature", before.as_deref(), &from)
            .await
            .unwrap_err();
        assert!(format!("{:#}", err).contains("not force-pushing"));
        // The author's commit is still the remote tip.
        let remote = fetch_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(remote, author_tip);
    }

    /// Pushes one more commit to `feature` from `theirs` and syncs `mine`.
    fn author_adds_commit(theirs: &Path, msg: &str) {
        git_ok(theirs, &["fetch", "origin"]);
        git_ok(theirs, &["checkout", "-B", "feature", "origin/feature"]);
        std::fs::write(theirs.join(format!("{msg}.txt")), msg).unwrap();
        git_ok(theirs, &["add", "."]);
        git_ok(theirs, &["commit", "-m", msg]);
        git_ok(theirs, &["push", "origin", "HEAD:refs/heads/feature"]);
    }

    #[tokio::test]
    async fn test_force_push_rebased_refuses_rewind_during_rebase() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        author_adds_commit(&theirs, "b");
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        let before = fetch_remote_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);

        // The author drops "b" (rewinds to "base") while the rebase runs.
        git_ok(&theirs, &["checkout", "-B", "feature", "origin/feature"]);
        git_ok(&theirs, &["reset", "--hard", "HEAD~1"]);
        git_ok(
            &theirs,
            &["push", "--force", "origin", "HEAD:refs/heads/feature"],
        );
        let rewound = resolve_ref(&theirs, "HEAD").await.unwrap();

        let err = force_push_rebased(&mine, "feature", before.as_deref(), &from)
            .await
            .unwrap_err();
        assert!(format!("{:#}", err).contains("changed during the rebase"));
        assert_eq!(fetch_remote_tip(&mine, "feature").await.unwrap(), rewound);
    }

    #[tokio::test]
    async fn test_force_push_rebased_refuses_rewind_between_sync_and_rebase() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        author_adds_commit(&theirs, "b");
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        // The author drops "b" right after the sync, before the rebase starts.
        git_ok(&theirs, &["reset", "--hard", "HEAD~1"]);
        git_ok(
            &theirs,
            &["push", "--force", "origin", "HEAD:refs/heads/feature"],
        );
        let rewound = resolve_ref(&theirs, "HEAD").await.unwrap();

        let before = integrated_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);

        assert!(
            force_push_rebased(&mine, "feature", before.as_deref(), &from)
                .await
                .is_err()
        );
        assert_eq!(fetch_remote_tip(&mine, "feature").await.unwrap(), rewound);
    }

    #[tokio::test]
    async fn test_sync_up_to_date_when_head_is_remote_tip_despite_stale_baseline() {
        // No checkpoint yet, and the shared tracking ref is stale and not an
        // ancestor of the remote tip (rewritten), but HEAD already is the tip.
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        force_push_rewrite(&theirs);
        let tip = resolve_ref(&theirs, "HEAD").await.unwrap().unwrap();
        git_ok(&mine, &["fetch", "origin", "feature"]);
        git_ok(&mine, &["reset", "--hard", &tip]);
        // Make the tracking ref stale: point it back at the pre-rewrite base.
        git_ok(
            &mine,
            &["update-ref", "refs/remotes/origin/feature", "HEAD@{1}"],
        );

        assert_eq!(
            sync_with_remote_branch(&mine, "feature").await.unwrap(),
            RemoteSync::UpToDate
        );
    }

    #[tokio::test]
    async fn test_unreachable_remote_is_a_fetch_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        git_ok(
            &mine,
            &["remote", "set-url", "origin", "/nonexistent/origin.git"],
        );
        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(is_remote_fetch_error(&err), "{err:#}");
    }

    #[tokio::test]
    async fn test_rewrite_refusal_is_not_a_fetch_error() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        std::fs::write(mine.join("mine.txt"), "mine").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion fix"]);
        force_push_rewrite(&theirs);
        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(!is_remote_fetch_error(&err), "{err:#}");
    }

    #[tokio::test]
    async fn test_sync_leaves_in_progress_rebase_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        author_adds_commit(&theirs, "b");

        // Start a conflicting rebase in `mine` and leave it half-done, as an
        // agent resolving conflicts would.
        git_ok(&mine, &["checkout", "-b", "side", "HEAD"]);
        std::fs::write(mine.join("base.txt"), "side").unwrap();
        git_ok(&mine, &["commit", "-am", "side edit"]);
        git_ok(&mine, &["checkout", "feature"]);
        std::fs::write(mine.join("base.txt"), "feature").unwrap();
        git_ok(&mine, &["commit", "-am", "feature edit"]);
        let status = std::process::Command::new("git")
            .args(["rebase", "side"])
            .current_dir(&mine)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(!status.status.success(), "rebase should stop on a conflict");
        std::fs::write(mine.join("base.txt"), "resolved by agent").unwrap();

        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("rebase is in progress"),
            "{err:#}"
        );
        // The in-progress rebase and the resolution edit survive.
        assert_eq!(operation_in_progress(&mine).await.unwrap(), Some("rebase"));
        assert_eq!(
            std::fs::read_to_string(mine.join("base.txt")).unwrap(),
            "resolved by agent"
        );
    }

    #[tokio::test]
    async fn test_operation_in_progress_between_cherry_picks() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        git_ok(&mine, &["checkout", "-b", "side"]);
        for text in ["one", "two"] {
            std::fs::write(mine.join("base.txt"), text).unwrap();
            git_ok(&mine, &["commit", "-am", text]);
        }
        git_ok(&mine, &["checkout", "feature"]);
        std::fs::write(mine.join("base.txt"), "feature").unwrap();
        git_ok(&mine, &["commit", "-am", "feature edit"]);
        assert_eq!(operation_in_progress(&mine).await.unwrap(), None);
        let pick = run_git_in(&mine, &["cherry-pick", "side~2..side"])
            .await
            .unwrap();
        assert!(!pick.status.success(), "should stop on a conflict");
        let op = operation_in_progress(&mine).await.unwrap();
        assert_eq!(op, Some("cherry-pick"));
        // Committed, with the second commit still to be picked.
        git_ok(&mine, &["commit", "-am", "resolved"]);
        let op = operation_in_progress(&mine).await.unwrap();
        assert_eq!(op, Some("cherry-pick or revert"));
    }

    #[tokio::test]
    async fn test_sync_says_how_to_end_abandoned_cherry_picks() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        git_ok(&mine, &["checkout", "-b", "side"]);
        for text in ["one", "two", "three"] {
            std::fs::write(mine.join("base.txt"), text).unwrap();
            git_ok(&mine, &["commit", "-am", text]);
        }
        git_ok(&mine, &["checkout", "feature"]);
        std::fs::write(mine.join("base.txt"), "feature").unwrap();
        git_ok(&mine, &["commit", "-am", "feature edit"]);
        let pick = run_git_in(&mine, &["cherry-pick", "side~3..side"])
            .await
            .unwrap();
        assert!(!pick.status.success(), "should stop on a conflict");
        // Given up, but git still has the series.
        git_ok(&mine, &["reset", "--hard"]);
        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(err.to_string().contains("git cherry-pick --quit"), "{err}");

        let head = resolve_ref(&mine, "HEAD").await.unwrap();
        git_ok(&mine, &["cherry-pick", "--quit"]);
        assert_eq!(resolve_ref(&mine, "HEAD").await.unwrap(), head);
        sync_with_remote_branch(&mine, "feature").await.unwrap();
    }

    #[tokio::test]
    async fn test_has_unpushed_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert!(!has_unpushed_commits(&mine, "feature").await.unwrap());
        std::fs::write(mine.join("c.txt"), "c").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "local"]);
        assert!(has_unpushed_commits(&mine, "feature").await.unwrap());
        sync_and_push(&mine, "feature").await.unwrap();
        assert!(!has_unpushed_commits(&mine, "feature").await.unwrap());
    }

    #[test]
    fn test_status_has_pending_changes() {
        assert!(!status_has_pending_changes(b"", true));
        assert!(!status_has_pending_changes(
            b"?? .gru_pr_state.json\n?? events.jsonl\n?? PR_DESCRIPTION.md\n?? gru.log\n",
            true
        ));
        // Not the legacy layout: they are ordinary untracked files.
        assert!(status_has_pending_changes(b"?? events.jsonl\n", false));
        assert!(status_has_pending_changes(b" M src/a.rs\n", true));
        assert!(status_has_pending_changes(
            b"?? .gru_pr_state.json\n?? new.rs\n",
            true
        ));
    }

    #[tokio::test]
    async fn test_head_differs_from_pushed_tip_when_checkpoint_lags() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        // A push made outside Gru's helpers moves the remote-tracking ref but
        // not the checkpoint.
        std::fs::write(mine.join("d.txt"), "d").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "pushed elsewhere"]);
        git_ok(&mine, &["push", "origin", "HEAD:refs/heads/feature"]);
        assert!(!head_differs_from_pushed_tip(&mine, "feature")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_head_differs_from_pushed_tip() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert!(!head_differs_from_pushed_tip(&mine, "feature")
            .await
            .unwrap());
        // Unpublished commit.
        std::fs::write(mine.join("c.txt"), "c").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "local"]);
        assert!(head_differs_from_pushed_tip(&mine, "feature")
            .await
            .unwrap());
        sync_and_push(&mine, "feature").await.unwrap();
        assert!(!head_differs_from_pushed_tip(&mine, "feature")
            .await
            .unwrap());
        // Rewind behind the pushed tip.
        git_ok(&mine, &["reset", "--hard", "HEAD~1"]);
        assert!(!has_unpushed_commits(&mine, "feature").await.unwrap());
        assert!(head_differs_from_pushed_tip(&mine, "feature")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_sync_and_push_refuses_off_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        git_ok(&mine, &["checkout", "-q", "--detach"]);
        let err = sync_and_push(&mine, "feature").await.unwrap_err();
        assert!(err.to_string().contains("refusing to push"));
        git_ok(&mine, &["checkout", "-q", "-b", "other"]);
        assert!(sync_and_push(&mine, "feature").await.is_err());
        // A tag with the branch's name doesn't confuse the check.
        git_ok(&mine, &["checkout", "-q", "feature"]);
        git_ok(&mine, &["tag", "feature"]);
        assert!(sync_and_push(&mine, "feature").await.is_ok());
    }

    #[tokio::test]
    async fn test_outgoing_changed_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert!(outgoing_changed_paths(&mine, "feature")
            .await
            .unwrap()
            .is_empty());
        std::fs::create_dir_all(mine.join(".github")).unwrap();
        std::fs::write(mine.join(".github/MERGE_POLICY.md"), "rules").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "add policy"]);
        assert_eq!(
            outgoing_changed_paths(&mine, "feature").await.unwrap(),
            vec![".github/MERGE_POLICY.md".to_string()]
        );
        sync_and_push(&mine, "feature").await.unwrap();
        assert!(outgoing_changed_paths(&mine, "feature")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_checkpoint_is_per_branch() {
        // Sync `feature`, then switch the same checkout to an unrelated
        // branch. Its first sync must not be compared with `feature`'s record.
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        author_adds_commit(&theirs, "feature-only");
        sync_with_remote_branch(&mine, "feature").await.unwrap();

        git_ok(&theirs, &["checkout", "--orphan", "other"]);
        git_ok(&theirs, &["rm", "-rf", "--cached", "."]);
        std::fs::write(theirs.join("other.txt"), "o").unwrap();
        git_ok(&theirs, &["add", "other.txt"]);
        git_ok(&theirs, &["commit", "-m", "other root"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/other"]);
        git_ok(&mine, &["fetch", "origin"]);
        git_ok(&mine, &["checkout", "-b", "other", "origin/other"]);

        assert_eq!(
            sync_with_remote_branch(&mine, "other").await.unwrap(),
            RemoteSync::UpToDate
        );
        assert_ne!(
            integrated_tip(&mine, "other").await.unwrap(),
            integrated_tip(&mine, "feature").await.unwrap()
        );
    }

    #[tokio::test]
    async fn test_force_push_rebased_refuses_when_remote_ahead_before_rebase() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        author_adds_commit(&theirs, "unpulled");
        // `mine` never integrated "unpulled".
        let before = fetch_remote_tip(&mine, "feature").await.unwrap();
        let from = head_sha(&mine).await.unwrap();
        rebase_onto_new_main(&mine, &theirs);

        let err = force_push_rebased(&mine, "feature", before.as_deref(), &from)
            .await
            .unwrap_err();
        assert!(format!("{:#}", err).contains("not part of the rebase"));
    }

    #[tokio::test]
    async fn test_rewind_of_gru_push_is_detected() {
        // Synced at A, Gru pushes B, the author rewinds to A.
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        let a = head_sha(&mine).await.unwrap();
        std::fs::write(mine.join("b.txt"), "b").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "agent b"]);
        assert_eq!(
            sync_and_push(&mine, "feature").await.unwrap(),
            SyncedPush::Pushed
        );

        let bare = tmp.path().join("origin.git");
        git_ok(&bare, &["update-ref", "refs/heads/feature", &a]);

        // Not "up to date": HEAD would push "agent b" back. HEAD has nothing
        // beyond what was pushed, so it follows the rewind.
        let result = sync_with_remote_branch(&mine, "feature").await.unwrap();
        assert_eq!(result, RemoteSync::ResetToRemote);
        assert_eq!(log_subjects(&mine), vec!["base"]);
        assert_eq!(
            sync_and_push(&mine, "feature").await.unwrap(),
            SyncedPush::NothingToPush
        );
    }

    #[tokio::test]
    async fn test_sync_and_push_integrates_author_commits_then_pushes() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        author_adds_commit(&theirs, "author");
        std::fs::write(mine.join("fix.txt"), "fix").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "fix"]);

        assert_eq!(
            sync_and_push(&mine, "feature").await.unwrap(),
            SyncedPush::Pushed
        );
        assert_eq!(
            fetch_remote_tip(&mine, "feature").await.unwrap(),
            Some(head_sha(&mine).await.unwrap())
        );
        assert_eq!(log_subjects(&mine), vec!["fix", "author", "base"]);
    }

    #[tokio::test]
    async fn test_sync_and_push_does_not_recreate_deleted_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, _theirs) = setup_shared_branch(tmp.path());
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        std::fs::write(mine.join("fix.txt"), "fix").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "fix"]);
        // The PR merged and GitHub auto-deleted its branch.
        let bare = tmp.path().join("origin.git");
        git_ok(&bare, &["update-ref", "-d", "refs/heads/feature"]);

        assert_eq!(
            sync_and_push(&mine, "feature").await.unwrap(),
            SyncedPush::RemoteBranchMissing
        );
        assert_eq!(fetch_remote_tip(&mine, "feature").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_sync_and_push_refuses_on_rewind_with_local_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());
        author_adds_commit(&theirs, "b");
        sync_with_remote_branch(&mine, "feature").await.unwrap();
        std::fs::write(mine.join("c.txt"), "c").unwrap();
        git_ok(&mine, &["add", "."]);
        git_ok(&mine, &["commit", "-m", "minion c"]);
        // Author drops "b".
        git_ok(&theirs, &["reset", "--hard", "HEAD~1"]);
        git_ok(
            &theirs,
            &["push", "--force", "origin", "HEAD:refs/heads/feature"],
        );
        let rewound = resolve_ref(&theirs, "HEAD").await.unwrap();

        assert!(sync_and_push(&mine, "feature").await.is_err());
        assert_eq!(fetch_remote_tip(&mine, "feature").await.unwrap(), rewound);
    }

    #[tokio::test]
    async fn test_sync_with_remote_branch_conflict_aborts_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, theirs) = setup_shared_branch(tmp.path());

        std::fs::write(theirs.join("base.txt"), "theirs").unwrap();
        git_ok(&theirs, &["commit", "-am", "author edit"]);
        git_ok(&theirs, &["push", "origin", "HEAD:refs/heads/feature"]);

        std::fs::write(mine.join("base.txt"), "mine").unwrap();
        git_ok(&mine, &["commit", "-am", "minion edit"]);

        let err = sync_with_remote_branch(&mine, "feature").await.unwrap_err();
        assert!(format!("{:#}", err).contains("Could not rebase"));
        // Rebase was aborted: local history is untouched.
        assert_eq!(log_subjects(&mine), vec!["minion edit", "base"]);
        assert!(!mine.join(".git/rebase-merge").exists());
        assert!(!mine.join(".git/rebase-apply").exists());
    }
}
